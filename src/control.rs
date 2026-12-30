use crate::cookie_graph::CookieFilter;
use crate::mcp::handle_mcp_in_process;
use crate::state::{DaemonState, RegisterWorktreeRequest, WaitReadyOptions};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;

#[derive(Debug, Deserialize)]
struct CookieModeReq {
    #[serde(default)]
    isolated: bool,
    #[serde(default)]
    transitive: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct CookieGroupReq {
    name: String,
    members: Vec<String>,
    #[serde(default)]
    only: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CookieLinkReq {
    from: String,
    to: String,
    #[serde(default)]
    bidirectional: bool,
    #[serde(default)]
    transitive: Option<bool>,
    #[serde(default)]
    only: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CookieUnlinkReq {
    from: String,
    to: String,
    #[serde(default = "default_true")]
    bidirectional: bool,
}

#[derive(Debug, Default, Deserialize)]
struct WaitBodyReq {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    expected_status: Option<u16>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    wake: Option<bool>,
}

fn default_true() -> bool {
    true
}

pub async fn serve_control_api(state: Arc<DaemonState>, listener: TcpListener) -> std::io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let state = Arc::clone(&state);

        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<Incoming>| {
                let state = Arc::clone(&state);
                async move { Ok::<_, Infallible>(handle_control(state, req).await) }
            });
            let _ = http1::Builder::new()
                .keep_alive(true)
                .pipeline_flush(true)
                .serve_connection(io, svc)
                .await;
        });
    }
}

pub async fn bind_control_listener(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await
}

async fn handle_control(state: Arc<DaemonState>, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    match (method, path.as_str()) {
        // Shared Streamable HTTP MCP endpoint: ONE daemon serves ALL 50 AI agents with zero extra processes!
        (Method::POST, "/mcp") => {
            let body = match req.into_body().collect().await {
                Ok(c) => c.to_bytes(),
                Err(e) => return json_err(StatusCode::BAD_REQUEST, &format!("read error: {e}")),
            };
            match handle_mcp_in_process(&state, &body).await {
                Some(resp_bytes) => Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .header("mcp-session-id", "wt-host-daemon")
                    .body(Full::new(resp_bytes))
                    .unwrap(),
                None => Response::builder()
                    .status(StatusCode::ACCEPTED)
                    .header("mcp-session-id", "wt-host-daemon")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            }
        }
        (Method::DELETE, "/mcp") => Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Full::new(Bytes::new()))
            .unwrap(),
        (Method::GET, "/mcp") => Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header("allow", "POST, DELETE")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(
                br#"{"error":"use POST /mcp for Streamable HTTP MCP requests"}"#,
            )))
            .unwrap(),
        (Method::GET, "/api/health") => {
            json_ok(&serde_json::json!({
                "ok": true,
                "instance": state.instance,
                "auto_started": state.auto_started.get(),
            }))
        }
        (Method::GET, "/api/status") => {
            let mut buf = Vec::with_capacity(8192);
            if state.write_status_json(&mut buf).await.is_ok() {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Full::new(Bytes::from(buf)))
                    .unwrap()
            } else {
                json_err(StatusCode::INTERNAL_SERVER_ERROR, "status serialize error")
            }
        }
        (Method::GET, "/api/cookies") => {
            let snap = state.cookie_graph.read().await.snapshot();
            json_ok(&snap)
        }
        (Method::POST, "/api/worktrees") => {
            let body = match read_json::<RegisterWorktreeRequest>(req).await {
                Ok(v) => v,
                Err(e) => return json_err(StatusCode::BAD_REQUEST, &e),
            };
            match state.register_worktree(body).await {
                Ok(snap) => json_ok(&snap),
                Err(e) => json_err(StatusCode::BAD_REQUEST, &e),
            }
        }
        (Method::POST, "/api/cookies/mode") => {
            let body = match read_json::<CookieModeReq>(req).await {
                Ok(v) => v,
                Err(e) => return json_err(StatusCode::BAD_REQUEST, &e),
            };
            let mut g = state.cookie_graph.write().await;
            if body.isolated {
                g.set_isolated();
            }
            if let Some(t) = body.transitive {
                g.set_default_transitive(t);
            }
            let snap = g.snapshot();
            drop(g);
            state.mark_persist_dirty();
            json_ok(&snap)
        }
        (Method::POST, "/api/cookies/group") => {
            let body = match read_json::<CookieGroupReq>(req).await {
                Ok(v) => v,
                Err(e) => return json_err(StatusCode::BAD_REQUEST, &e),
            };
            let mut g = state.cookie_graph.write().await;
            g.upsert_group(
                body.name,
                body.members,
                CookieFilter {
                    only: body.only,
                    exclude: body.exclude,
                },
            );
            let snap = g.snapshot();
            drop(g);
            state.mark_persist_dirty();
            json_ok(&snap)
        }
        (Method::POST, "/api/cookies/link") => {
            let body = match read_json::<CookieLinkReq>(req).await {
                Ok(v) => v,
                Err(e) => return json_err(StatusCode::BAD_REQUEST, &e),
            };
            let mut g = state.cookie_graph.write().await;
            g.add_link(
                body.from,
                body.to,
                body.bidirectional,
                body.transitive,
                CookieFilter {
                    only: body.only,
                    exclude: body.exclude,
                },
            );
            let snap = g.snapshot();
            drop(g);
            state.mark_persist_dirty();
            json_ok(&snap)
        }
        (Method::POST, "/api/cookies/unlink") | (Method::DELETE, "/api/cookies/link") => {
            let body = match read_json::<CookieUnlinkReq>(req).await {
                Ok(v) => v,
                Err(e) => return json_err(StatusCode::BAD_REQUEST, &e),
            };
            let mut g = state.cookie_graph.write().await;
            let removed = g.remove_link(&body.from, &body.to, body.bidirectional);
            let snap = g.snapshot();
            drop(g);
            state.mark_persist_dirty();
            json_ok(&serde_json::json!({ "removed": removed, "cookies": snap }))
        }
        (Method::GET, p) if p.starts_with("/api/worktrees/") => {
            let name = &p["/api/worktrees/".len()..];
            match state.get_worktree(name).await {
                Some(entry) => json_ok(&state.snapshot_entry(&entry).await),
                None => json_err(StatusCode::NOT_FOUND, "unknown worktree"),
            }
        }
        (Method::DELETE, p) if p.starts_with("/api/worktrees/") => {
            let name = &p["/api/worktrees/".len()..];
            let removed = state.remove_worktree(name).await;
            json_ok(&serde_json::json!({ "removed": removed }))
        }
        (Method::POST, p) if p.starts_with("/api/worktrees/") && p.ends_with("/wait") => {
            let name = p["/api/worktrees/".len()..p.len() - "/wait".len()].to_string();
            let raw = req
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let body: WaitBodyReq = if raw.is_empty() {
                WaitBodyReq::default()
            } else {
                match serde_json::from_slice(&raw) {
                    Ok(v) => v,
                    Err(e) => return json_err(StatusCode::BAD_REQUEST, &format!("invalid JSON: {e}")),
                }
            };
            let res = state
                .wait_ready(WaitReadyOptions {
                    worktree: name,
                    path: body.path,
                    expected_status: body.expected_status,
                    timeout_ms: body.timeout_ms.unwrap_or(30_000),
                    wake: body.wake.unwrap_or(true),
                })
                .await;
            json_ok(&res)
        }
        (Method::POST, p) if p.starts_with("/api/worktrees/") && p.ends_with("/wake") => {
            let name = &p["/api/worktrees/".len()..p.len() - "/wake".len()];
            let Some(entry) = state.get_worktree(name).await else {
                return json_err(StatusCode::NOT_FOUND, "worktree not found");
            };
            match state.ensure_awake(&entry).await {
                Ok(()) => json_ok(&state.snapshot_entry(&entry).await),
                Err(e) => json_err(StatusCode::BAD_GATEWAY, &e),
            }
        }
        (Method::POST, p) if p.starts_with("/api/worktrees/") && p.ends_with("/sleep") => {
            let name = &p["/api/worktrees/".len()..p.len() - "/sleep".len()];
            let Some(entry) = state.get_worktree(name).await else {
                return json_err(StatusCode::NOT_FOUND, "worktree not found");
            };
            let stopped = state.stop_entry(&entry).await;
            json_ok(&serde_json::json!({ "slept": stopped, "worktree": state.snapshot_entry(&entry).await }))
        }
        (Method::GET, p) if p.starts_with("/api/logs/") => {
            let name = &p["/api/logs/".len()..];
            let Some(entry) = state.get_worktree(name).await else {
                return json_err(StatusCode::NOT_FOUND, "worktree not found");
            };
            let lines: Vec<String> = entry.logs.lock().await.iter().cloned().collect();
            json_ok(&serde_json::json!({ "worktree": entry.name, "lines": lines }))
        }
        (Method::DELETE, p) if p.starts_with("/api/cookies/group/") => {
            let name = &p["/api/cookies/group/".len()..];
            let mut g = state.cookie_graph.write().await;
            let removed = g.remove_group(name);
            let snap = g.snapshot();
            drop(g);
            state.mark_persist_dirty();
            json_ok(&serde_json::json!({ "removed": removed, "cookies": snap }))
        }
        (Method::DELETE, p) if p.starts_with("/api/cookies/jar/") => {
            let name = &p["/api/cookies/jar/".len()..];
            state.clear_worktree_jar(name).await;
            json_ok(&serde_json::json!({ "cleared": name }))
        }
        _ => json_err(StatusCode::NOT_FOUND, "unknown control API endpoint"),
    }
}

async fn read_json<T: for<'de> Deserialize<'de>>(req: Request<Incoming>) -> Result<T, String> {
    let bytes = req
        .into_body()
        .collect()
        .await
        .map_err(|e| format!("failed to read body: {e}"))?
        .to_bytes();
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid JSON: {e}"))
}

fn json_ok<T: serde::Serialize>(val: &T) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec_pretty(val).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

fn json_err(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(&serde_json::json!({ "error": msg })).unwrap_or_default();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}
