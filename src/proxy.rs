use crate::state::{connect_loopback, strip_port, DaemonState, WorktreeEntry};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, ACCESS_CONTROL_ALLOW_ORIGIN, CONNECTION, COOKIE, HOST, LOCATION,
    ORIGIN, REFERER, SET_COOKIE, UPGRADE,
};
use http::{Request, Response, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use std::collections::HashSet;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

type ProxyBody = BoxBody<Bytes, hyper::Error>;

pub struct ProxyServer {
    state: Arc<DaemonState>,
    client: Client<HttpConnector, Incoming>,
}

impl ProxyServer {
    pub fn new(state: Arc<DaemonState>) -> Arc<Self> {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.enforce_http(false);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(64)
            .build(connector);
        Arc::new(Self { state, client })
    }

    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        loop {
            let (stream, _remote) = listener.accept().await?;
            let _ = stream.set_nodelay(true);
            let proxy = Arc::clone(&self);

            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let proxy = Arc::clone(&proxy);
                    async move { Ok::<_, Infallible>(proxy.handle_request(req).await) }
                });
                let builder = auto::Builder::new(TokioExecutor::new());
                let _ = builder.serve_connection_with_upgrades(io, svc).await;
            });
        }
    }

    async fn handle_request(self: Arc<Self>, req: Request<Incoming>) -> Response<ProxyBody> {
        self.state
            .metrics
            .requests_total
            .fetch_add(1, Ordering::Relaxed);

        let path = req.uri().path().to_string();
        let query = req.uri().query().map(|q| q.to_string());

        // Built-in introspection & health endpoints on any host.
        if path == "/__wt/health" {
            return text_response(StatusCode::OK, "ok\n");
        }
        if path == "/__wt/status" {
            let snap = self.state.status_snapshot().await;
            let body = serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".into());
            return json_response(StatusCode::OK, body);
        }

        let host_header = req
            .headers()
            .get(HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("")
            .to_string();
        let host_only = strip_port(&host_header).to_ascii_lowercase();

        // 1. Resolve target worktree (subdomain match vs bare localhost OAuth callback).
        let mut is_oauth_callback = false;
        let entry: Option<Arc<WorktreeEntry>> = if is_bare_localhost(&host_only) {
            // Check pending OAuth callback routing first!
            let oauth_match = self
                .state
                .oauth_router
                .lock()
                .await
                .resolve_callback(&path, query.as_deref());

            if let Some(flow) = oauth_match {
                is_oauth_callback = true;
                self.state
                    .metrics
                    .oauth_callbacks_routed
                    .fetch_add(1, Ordering::Relaxed);
                self.state.get_worktree(&flow.worktree).await
            } else if let Some(def_name) = self.state.default_worktree.read().await.clone() {
                self.state.get_worktree(&def_name).await
            } else {
                None
            }
        } else {
            self.state.resolve_host(&host_header).await
        };

        let Some(entry) = entry else {
            if is_bare_localhost(&host_only) {
                return self.render_index_page().await;
            }
            return text_response(
                StatusCode::NOT_FOUND,
                format!(
                    "wt-host: unknown worktree host '{host_header}'.\nInspect active routes at http://localhost:{}/__wt/status\n",
                    self.state.proxy_port
                ),
            );
        };

        // 2. Wake managed worktree on demand if sleeping.
        entry.requests_total.fetch_add(1, Ordering::Relaxed);
        entry.active_connections.fetch_add(1, Ordering::Relaxed);
        let _conn_guard = ActiveConnGuard(Arc::clone(&entry));

        if let Err(err) = self.state.ensure_awake(&entry).await {
            return text_response(StatusCode::BAD_GATEWAY, format!("wt-host wake error: {err}\n"));
        }

        // 3. Detect WebSocket upgrade and proxy bidirectionally.
        if is_websocket_upgrade(&req) {
            self.state
                .metrics
                .websocket_upgrades
                .fetch_add(1, Ordering::Relaxed);
            return self.handle_websocket_upgrade(req, entry).await;
        }

        // 4. Regular HTTP/1.1 reverse proxy with Header Spoofing + Cookie Graph + OAuth capture.
        self.handle_http_proxy(req, entry, is_oauth_callback).await
    }

    async fn handle_http_proxy(
        &self,
        mut req: Request<Incoming>,
        entry: Arc<WorktreeEntry>,
        is_oauth_callback: bool,
    ) -> Response<ProxyBody> {
        let req_path = req.uri().path().to_string();
        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");

        let public_origin = entry.public_url(self.state.proxy_port);
        let virtual_host = format!("localhost:{}", entry.virtual_port);
        let virtual_origin = format!("http://{virtual_host}");

        // Build upstream URI pointing directly to the worktree's real internal port.
        let upstream_uri: Uri = match format!("http://127.0.0.1:{}{}", entry.real_port, path_and_query)
            .parse()
        {
            Ok(u) => u,
            Err(e) => return text_response(StatusCode::BAD_REQUEST, format!("invalid URI: {e}\n")),
        };
        *req.uri_mut() = upstream_uri;

        // Rewrite request headers (Host/Origin/Referer/X-Forwarded-*) + inject Cookie Graph jar.
        self.rewrite_request_headers(
            req.headers_mut(),
            &entry,
            &req_path,
            &public_origin,
            &virtual_host,
            &virtual_origin,
        )
        .await;

        let upstream_resp = match self.client.request(req).await {
            Ok(r) => r,
            Err(err) => {
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "wt-host: backend for '{}' (127.0.0.1:{}) unreachable: {err}\n",
                        entry.name, entry.real_port
                    ),
                );
            }
        };

        entry.touch();
        let (mut parts, body) = upstream_resp.into_parts();

        self.rewrite_response_headers(
            &mut parts,
            &entry,
            &public_origin,
            &virtual_origin,
            is_oauth_callback,
        )
        .await;

        Response::from_parts(parts, body.boxed())
    }

    async fn handle_websocket_upgrade(
        &self,
        mut req: Request<Incoming>,
        entry: Arc<WorktreeEntry>,
    ) -> Response<ProxyBody> {
        let req_path = req.uri().path().to_string();
        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/")
            .to_string();

        let public_origin = entry.public_url(self.state.proxy_port);
        let virtual_host = format!("localhost:{}", entry.virtual_port);
        let virtual_origin = format!("http://{virtual_host}");

        let upstream_stream = match connect_loopback(entry.real_port).await {
            Ok(s) => s,
            Err(e) => {
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "wt-host: websocket backend '{}' (:{}) unreachable: {e}\n",
                        entry.name, entry.real_port
                    ),
                );
            }
        };

        let (mut sender, conn) =
            match hyper::client::conn::http1::handshake(TokioIo::new(upstream_stream)).await {
                Ok(pair) => pair,
                Err(e) => {
                    return text_response(
                        StatusCode::BAD_GATEWAY,
                        format!("wt-host: upstream ws handshake failed: {e}\n"),
                    );
                }
            };

        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });

        // Build clean empty-body upgrade request with rewritten headers.
        let mut up_req_builder = Request::builder()
            .method(req.method().clone())
            .uri(path_and_query);
        for (k, v) in req.headers() {
            up_req_builder = up_req_builder.header(k, v);
        }
        let mut up_req = match up_req_builder.body(Full::new(Bytes::new())) {
            Ok(r) => r,
            Err(e) => {
                return text_response(StatusCode::INTERNAL_SERVER_ERROR, format!("ws build err: {e}\n"));
            }
        };

        self.rewrite_request_headers(
            up_req.headers_mut(),
            &entry,
            &req_path,
            &public_origin,
            &virtual_host,
            &virtual_origin,
        )
        .await;

        let mut up_resp = match sender.send_request(up_req).await {
            Ok(r) => r,
            Err(e) => {
                return text_response(StatusCode::BAD_GATEWAY, format!("ws upstream err: {e}\n"));
            }
        };

        if up_resp.status() != StatusCode::SWITCHING_PROTOCOLS {
            let (mut parts, body) = up_resp.into_parts();
            self.rewrite_response_headers(&mut parts, &entry, &public_origin, &virtual_origin, false)
                .await;
            return Response::from_parts(parts, body.boxed());
        }

        let mut client_resp = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
        for (k, v) in up_resp.headers() {
            client_resp = client_resp.header(k, v);
        }

        let client_upgrade = hyper::upgrade::on(&mut req);
        let upstream_upgrade = hyper::upgrade::on(&mut up_resp);
        let entry_for_ws = Arc::clone(&entry);

        tokio::spawn(async move {
            entry_for_ws
                .active_connections
                .fetch_add(1, Ordering::Relaxed);
            let _guard = ActiveConnGuard(Arc::clone(&entry_for_ws));

            if let (Ok(client_upgraded), Ok(upstream_upgraded)) =
                (client_upgrade.await, upstream_upgrade.await)
            {
                let mut c = TokioIo::new(client_upgraded);
                let mut u = TokioIo::new(upstream_upgraded);
                let _ = tokio::io::copy_bidirectional(&mut c, &mut u).await;
                entry_for_ws.touch();
            }
        });

        client_resp
            .body(empty_body())
            .unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "ws build failed"))
    }

    async fn rewrite_request_headers(
        &self,
        headers: &mut http::HeaderMap,
        entry: &WorktreeEntry,
        req_path: &str,
        public_origin: &str,
        virtual_host: &str,
        virtual_origin: &str,
    ) {
        if entry.spoof_localhost {
            if let Ok(hv) = HeaderValue::from_str(virtual_host) {
                headers.insert(HOST, hv);
            }
            // Strip/align X-Forwarded-Host & X-Forwarded-Proto so apps like Anara that compute
            // `resolveRequestOrigin()` from `x-forwarded-host` match `Origin: http://localhost:3000`.
            if let Ok(hv) = HeaderValue::from_str(virtual_host) {
                headers.insert(HeaderName::from_static("x-forwarded-host"), hv);
            }
            headers.insert(
                HeaderName::from_static("x-forwarded-proto"),
                HeaderValue::from_static("http"),
            );

            if let Some(orig) = headers.get(ORIGIN).and_then(|v| v.to_str().ok()).map(|s| s.to_string()) {
                if orig.eq_ignore_ascii_case(public_origin)
                    || orig.eq_ignore_ascii_case(&format!("https://{}", entry.host()))
                    || orig.eq_ignore_ascii_case(&format!("http://{}", entry.host()))
                {
                    if let Ok(hv) = HeaderValue::from_str(virtual_origin) {
                        headers.insert(ORIGIN, hv);
                    }
                }
            }

            if let Some(referer) = headers
                .get(REFERER)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
            {
                if let Some(rest) = strip_origin_prefix(&referer, public_origin) {
                    if let Ok(hv) = HeaderValue::from_str(&format!("{virtual_origin}{rest}")) {
                        headers.insert(REFERER, hv);
                    }
                }
            }
        }

        if let Ok(hv) = HeaderValue::from_str(&entry.name) {
            headers.insert(HeaderName::from_static("x-wt-host-worktree"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(public_origin) {
            headers.insert(HeaderName::from_static("x-wt-host-public-origin"), hv);
        }

        // Fast-path Cookie Graph injection: only parse/merge if worktree has jar entries.
        let browser_cookie = headers
            .get(COOKIE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let merged = {
            let graph = self.state.cookie_graph.read().await;
            if graph.has_jar_entries(&entry.name) {
                Some(graph.build_upstream_cookie_header(
                    &entry.name,
                    req_path,
                    browser_cookie.as_deref(),
                ))
            } else {
                None
            }
        };

        if let Some(maybe_cookie) = merged {
            match maybe_cookie {
                Some(val) => {
                    if let Ok(hv) = HeaderValue::from_str(&val) {
                        headers.insert(COOKIE, hv);
                    }
                }
                None => {
                    headers.remove(COOKIE);
                }
            }
        }
    }

    async fn rewrite_response_headers(
        &self,
        parts: &mut http::response::Parts,
        entry: &WorktreeEntry,
        public_origin: &str,
        virtual_origin: &str,
        is_oauth_callback: bool,
    ) {
        // 1. Inspect / rewrite Location header (OAuth initiation capture + redirect origin rewrite).
        if let Some(loc_raw) = parts
            .headers
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
        {
            if parts.status.is_redirection() {
                let is_oauth_init = self.state.oauth_router.lock().await.maybe_record_redirect(
                    &entry.name,
                    public_origin,
                    &loc_raw,
                    self.state.proxy_port,
                );

                if !is_oauth_init {
                    let rewritten = rewrite_location(
                        &loc_raw,
                        virtual_origin,
                        entry.virtual_port,
                        entry.real_port,
                        public_origin,
                        is_oauth_callback,
                    );
                    if let Some(new_loc) = rewritten {
                        if let Ok(hv) = HeaderValue::from_str(&new_loc) {
                            parts.headers.insert(LOCATION, hv);
                        }
                    }
                }
            }
        }

        // 2. Rewrite Access-Control-Allow-Origin if backend echoed localhost:<virtual_port>.
        if let Some(acao) = parts
            .headers
            .get(ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
        {
            if acao.eq_ignore_ascii_case(virtual_origin) {
                if let Ok(hv) = HeaderValue::from_str(public_origin) {
                    parts.headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, hv);
                }
            }
        }

        // 3. Process Set-Cookie headers through Cookie Graph Engine & drain any pending peer syncs.
        let raw_set_cookies: Vec<String> = parts
            .headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
            .collect();

        let has_jar = if raw_set_cookies.is_empty() {
            self.state.cookie_graph.read().await.has_jar_entries(&entry.name)
        } else {
            true
        };

        if has_jar {
            let mut graph = self.state.cookie_graph.write().await;
            let mut sanitized_out: Vec<String> = Vec::with_capacity(raw_set_cookies.len());
            let mut emitted_names: HashSet<String> = HashSet::new();

            for raw in &raw_set_cookies {
                if let Some(name) = raw.split('=').next().map(|s| s.trim().to_string()) {
                    emitted_names.insert(name);
                }
                // On an OAuth callback handled on bare `localhost:3000`, mark origin dirty too so
                // when the browser follows 302 to `<wt>.<repo>.localhost:3000`, it ALSO receives
                // the `Set-Cookie` on its worktree subdomain!
                if let Some(sanitized) =
                    graph.ingest_set_cookie(&entry.name, raw, is_oauth_callback)
                {
                    sanitized_out.push(sanitized);
                }
            }

            // Do not drain dirty cookies onto bare `localhost:3000` during OAuth callback;
            // hold them for the very next request on `<wt>.<repo>.localhost:3000`!
            if !is_oauth_callback {
                let dirty = graph.drain_dirty_set_cookies(&entry.name, &emitted_names);
                sanitized_out.extend(dirty);
            }

            if !raw_set_cookies.is_empty() || !sanitized_out.is_empty() {
                parts.headers.remove(SET_COOKIE);
                for sc in sanitized_out {
                    if let Ok(hv) = HeaderValue::from_str(&sc) {
                        parts.headers.append(SET_COOKIE, hv);
                    }
                }
            }
        }
    }

    async fn render_index_page(&self) -> Response<ProxyBody> {
        let snap = self.state.status_snapshot().await;
        let mut rows = String::new();
        for wt in &snap.worktrees {
            let peers = if wt.cookie_peers.is_empty() {
                "isolated".to_string()
            } else {
                wt.cookie_peers.join(", ")
            };
            rows.push_str(&format!(
                "<tr><td><a href=\"{url}\">{host}</a></td><td>{status:?}</td><td>:{vp} &rarr; :{rp}</td><td>{peers}</td></tr>",
                url = wt.public_url,
                host = wt.host,
                status = wt.status,
                vp = wt.virtual_port,
                rp = wt.real_port,
                peers = peers
            ));
        }
        if rows.is_empty() {
            rows.push_str("<tr><td colspan=\"4\">No worktrees registered yet. Run <code>wt-host run --worktree feat-a -- pnpm dev</code>.</td></tr>");
        }
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>wt-host</title>\
            <style>body{{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;max-width:860px;margin:40px auto;padding:0 16px;color:#111}}\
            table{{width:100%;border-collapse:collapse;margin-top:16px}}th,td{{text-align:left;padding:8px 10px;border-bottom:1px solid #ddd}}\
            a{{color:#0b57d0}}</style></head><body>\
            <h1>wt-host</h1><p>Proxy port: {port} &middot; Control API: <code>{ctrl}</code> &middot; <a href=\"/__wt/status\">/__wt/status</a></p>\
            <table><thead><tr><th>Worktree</th><th>Status</th><th>Port Map</th><th>Cookie Peers</th></tr></thead><tbody>{rows}</tbody></table>\
            </body></html>",
            port = snap.proxy_port,
            ctrl = snap.control_url,
            rows = rows
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .body(full_body(html))
            .unwrap()
    }
}

struct ActiveConnGuard(Arc<WorktreeEntry>);
impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::Relaxed);
        self.0.touch();
    }
}

fn is_bare_localhost(host_only: &str) -> bool {
    host_only.is_empty()
        || host_only == "localhost"
        || host_only == "127.0.0.1"
        || host_only == "::1"
}

fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    let has_upgrade_conn = req
        .headers()
        .get(CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().contains("upgrade"))
        .unwrap_or(false);
    let has_ws = req
        .headers()
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    has_upgrade_conn && has_ws
}

fn strip_origin_prefix<'a>(url: &'a str, origin: &str) -> Option<&'a str> {
    if url.len() >= origin.len() && url[..origin.len()].eq_ignore_ascii_case(origin) {
        let rest = &url[origin.len()..];
        if rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') {
            return Some(rest);
        }
    }
    None
}

fn rewrite_location(
    loc: &str,
    virtual_origin: &str,
    virtual_port: u16,
    real_port: u16,
    public_origin: &str,
    force_absolute_on_relative: bool,
) -> Option<String> {
    // On an OAuth callback handled on bare `localhost:3000`, a relative redirect like `Location: /dashboard`
    // MUST become `http://<wt>.<repo>.localhost:3000/dashboard` so the browser leaves bare localhost!
    if force_absolute_on_relative && loc.starts_with('/') && !loc.starts_with("//") {
        return Some(format!("{public_origin}{loc}"));
    }

    let local_origins = [
        virtual_origin.to_string(),
        format!("http://127.0.0.1:{virtual_port}"),
        format!("http://127.0.0.1:{real_port}"),
        format!("http://localhost:{real_port}"),
    ];
    for lo in &local_origins {
        if let Some(rest) = strip_origin_prefix(loc, lo) {
            return Some(format!("{public_origin}{rest}"));
        }
    }
    None
}

fn empty_body() -> ProxyBody {
    Full::new(Bytes::new()).map_err(|never| match never {}).boxed()
}

fn full_body(s: impl Into<Bytes>) -> ProxyBody {
    Full::new(s.into()).map_err(|never| match never {}).boxed()
}

fn text_response(status: StatusCode, body: impl Into<Bytes>) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(full_body(body))
        .unwrap()
}

fn json_response(status: StatusCode, body: impl Into<Bytes>) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .body(full_body(body))
        .unwrap()
}

pub async fn bind_proxy_listener(port: u16) -> std::io::Result<TcpListener> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpListener::bind(addr).await
}
