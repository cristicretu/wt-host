use crate::cookie_graph::{BrowserId, BROWSER_COOKIE};
use crate::state::{connect_loopback, strip_port, DaemonState, WorktreeEntry};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, ACCEPT, ACCESS_CONTROL_ALLOW_ORIGIN, CONNECTION, COOKIE, HOST,
    LOCATION, ORIGIN, REFERER, SET_COOKIE, UPGRADE,
};
use http::uri::{PathAndQuery, Scheme};
use http::{Request, Response, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use std::collections::HashSet;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// The proxy's private cookie selects a profile, never an upstream application cookie.
/// Capture the dirty bit from the same immutable view used to build this request.
struct BrowserCookies {
    id: Option<BrowserId>,
    dirty: bool,
    canonical: bool,
}

impl BrowserCookies {
    fn prepare(req: &mut Request<Incoming>, entry: &WorktreeEntry, canonical: bool) -> Self {
        let mut browser = Self {
            id: None,
            dirty: false,
            canonical,
        };
        let headers = req.headers();
        let Some(first) = headers.get(COOKIE) else {
            return browser;
        };
        // HTTP/2 may split cookies across multiple fields.
        if headers.get_all(COOKIE).iter().nth(1).is_none()
            && first.to_str().is_ok_and(|s| !s.contains(BROWSER_COOKIE))
        {
            return browser;
        }

        let mut clean = String::with_capacity(first.as_bytes().len());
        let mut seen = false;
        for value in headers.get_all(COOKIE) {
            let Ok(raw) = value.to_str() else { continue };
            for pair in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if let Some((name, value)) = pair.split_once('=') {
                    if name.trim() == BROWSER_COOKIE {
                        // Reject ambiguous markers rather than picking a profile by order.
                        browser.id = if !seen
                            && value.len() == 32
                            && value.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            BrowserId::from_str_radix(value, 16).ok()
                        } else {
                            None
                        };
                        seen = true;
                        continue;
                    }
                }
                if !clean.is_empty() {
                    clean.push_str("; ");
                }
                clean.push_str(pair);
            }
        }

        let cookie = if let Some(view) = browser.id.and_then(|id| entry.load_jar_view(id)) {
            browser.dirty = view.has_dirty;
            view.merge_cookie_header_hv(req.uri().path(), (!clean.is_empty()).then_some(&clean))
        } else if clean.is_empty() {
            None
        } else {
            HeaderValue::from_maybe_shared(clean).ok()
        };
        req.headers_mut().remove(COOKIE);
        if let Some(value) = cookie {
            req.headers_mut().insert(COOKIE, value);
        }
        browser
    }
}

/// Zero-DNS loopback connector that transparently handles IPv4 (`127.0.0.1`),
/// IPv6-only (`[::1]`, e.g. Vite `host: 'localhost'` on macOS), and dual-stack backends.
#[derive(Clone, Default)]
struct LoopbackConnector;

struct LoopbackStream(TokioIo<TcpStream>);

impl AsyncRead for LoopbackStream {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(self.0.inner_mut()).poll_read(cx, buf)
    }
}

impl AsyncWrite for LoopbackStream {
    #[inline]
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(self.0.inner_mut()).poll_write(cx, buf)
    }

    #[inline]
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(self.0.inner_mut()).poll_flush(cx)
    }

    #[inline]
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(self.0.inner_mut()).poll_shutdown(cx)
    }
}

impl hyper::rt::Read for LoopbackStream {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl hyper::rt::Write for LoopbackStream {
    #[inline]
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    #[inline]
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    #[inline]
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl Connection for LoopbackStream {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

impl tower_service::Service<Uri> for LoopbackConnector {
    type Response = LoopbackStream;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let port = dst.port_u16().unwrap_or(80);
        Box::pin(async move {
            let stream = connect_loopback(port).await?;
            Ok(LoopbackStream(TokioIo::new(stream)))
        })
    }
}

type ProxyBody = BoxBody<Bytes, hyper::Error>;

static HDR_X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
static HDR_X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
static HDR_X_WT_WORKTREE: HeaderName = HeaderName::from_static("x-wt-host-worktree");
static HDR_X_WT_PUBLIC_ORIGIN: HeaderName = HeaderName::from_static("x-wt-host-public-origin");
static HDR_X_WT_HOPS: HeaderName = HeaderName::from_static("x-wt-host-hops");
static HV_HTTP: HeaderValue = HeaderValue::from_static("http");
const MAX_PROXY_HOPS: u8 = 5;
static HV_HOPS: [HeaderValue; 6] = [
    HeaderValue::from_static("0"),
    HeaderValue::from_static("1"),
    HeaderValue::from_static("2"),
    HeaderValue::from_static("3"),
    HeaderValue::from_static("4"),
    HeaderValue::from_static("5"),
];

pub struct ProxyServer {
    state: Arc<DaemonState>,
    client: Client<LoopbackConnector, Incoming>,
}

impl ProxyServer {
    pub fn new(state: Arc<DaemonState>) -> Arc<Self> {
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(128)
            .build(LoopbackConnector);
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
                    async move { Ok::<_, Infallible>(proxy.handle_request(req, false).await) }
                });
                let _ = http1::Builder::new()
                    .keep_alive(true)
                    .pipeline_flush(true)
                    .serve_connection(io, svc)
                    .with_upgrades()
                    .await;
            });
        }
    }

    /// Serve HTTPS with ALPN HTTP/2 + HTTP/1.1 + WebSocket (`wss://`) upgrades.
    pub async fn serve_tls(
        self: Arc<Self>,
        listener: TcpListener,
        acceptor: TlsAcceptor,
    ) -> std::io::Result<()> {
        loop {
            let (stream, _remote) = listener.accept().await?;
            let _ = stream.set_nodelay(true);
            let proxy = Arc::clone(&self);
            let acceptor = acceptor.clone();

            tokio::spawn(async move {
                let Ok(tls_stream) = acceptor.accept(stream).await else {
                    return;
                };
                let io = TokioIo::new(tls_stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let proxy = Arc::clone(&proxy);
                    async move { Ok::<_, Infallible>(proxy.handle_request(req, true).await) }
                });
                let _ = auto::Builder::new(TokioExecutor::new())
                    .serve_connection_with_upgrades(io, svc)
                    .await;
            });
        }
    }

    async fn handle_request(
        self: Arc<Self>,
        mut req: Request<Incoming>,
        is_https: bool,
    ) -> Response<ProxyBody> {
        self.state
            .metrics
            .requests_total
            .fetch_add(1, Ordering::Relaxed);

        let path_ref = req.uri().path();
        // Fast prefix check avoids string comparisons for non-control traffic.
        if path_ref.starts_with("/__wt/") {
            if path_ref == "/__wt/health" {
                return text_response(StatusCode::OK, "ok\n");
            }
            if path_ref == "/__wt/status" {
                let snap = self.state.status_snapshot().await;
                let body = serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".into());
                return json_response(StatusCode::OK, body);
            }
        }

        // 0. Loop detection safeguard: stop infinite self-proxy loops (`508 Loop Detected`).
        let incoming_hops: u8 = req
            .headers()
            .get(&HDR_X_WT_HOPS)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u8>().ok())
            .unwrap_or(0);
        if incoming_hops >= MAX_PROXY_HOPS {
            return text_response(
                StatusCode::LOOP_DETECTED,
                format!(
                    "wt-host: proxy loop detected ({incoming_hops} hops). Upstream is proxying back to wt-host.\n"
                ),
            );
        }

        // HTTP/1.1 sends `Host` header; HTTP/2 sends `:authority` in `req.uri().authority()`.
        let host_header_opt = req
            .headers()
            .get(HOST)
            .and_then(|h| h.to_str().ok())
            .or_else(|| req.uri().authority().map(|a| a.as_str()));
        let host_no_port = host_header_opt.map(strip_port).unwrap_or("");

        // 1. O(1) zero-alloc route resolution (subdomain fast path vs bare localhost OAuth callback).
        let entry: Option<Arc<WorktreeEntry>> = if !is_bare_localhost_ci(host_no_port) {
            self.state.resolve_host_fast(host_header_opt.unwrap_or(""))
        } else {
            let path = path_ref.to_string();
            let query = req.uri().query().map(|q| q.to_string());
            let oauth_match = self
                .state
                .oauth_router
                .lock()
                .await
                .resolve_callback(&path, query.as_deref());

            if let Some(flow) = oauth_match {
                self.state
                    .metrics
                    .oauth_callbacks_routed
                    .fetch_add(1, Ordering::Relaxed);
                // Bare localhost has no repo-scoped browser cookie. Let the browser
                // present it on the worktree host, even for callbacks without state.
                // A state or path match alone must never grant access to a jar.
                let pq = req.uri().path_and_query().map_or("/", |p| p.as_str());
                return Response::builder()
                    .status(StatusCode::TEMPORARY_REDIRECT)
                    .header(LOCATION, format!("{}{pq}", flow.public_origin))
                    .header("cache-control", "no-store")
                    .body(empty_body())
                    .unwrap();
            } else if let Some(def_name) = self.state.default_worktree.read().await.clone() {
                self.state.get_worktree(&def_name).await
            } else {
                None
            }
        };

        let Some(entry) = entry else {
            let carry_pq = req
                .uri()
                .path_and_query()
                .map(|p| p.as_str())
                .unwrap_or("/");
            if is_bare_localhost_ci(host_no_port) {
                return self
                    .render_directory_page(StatusCode::OK, None, carry_pq, is_https)
                    .await;
            }
            let host_display = host_header_opt.unwrap_or("");
            let wants_html = req
                .headers()
                .get(ACCEPT)
                .and_then(|v| v.to_str().ok())
                .map(|a| a.contains("text/html"))
                .unwrap_or(false);
            if wants_html {
                return self
                    .render_directory_page(
                        StatusCode::NOT_FOUND,
                        Some(host_display),
                        carry_pq,
                        is_https,
                    )
                    .await;
            }
            return text_response(
                StatusCode::NOT_FOUND,
                format!(
                    "wt-host: unknown worktree host '{host_display}'.\nInspect active routes at http://localhost:{}/__wt/status\n",
                    self.state.proxy_port
                ),
            );
        };

        // 2. Wake managed worktree on demand if sleeping (1ns atomic check when already running).
        entry.requests_total.fetch_add(1, Ordering::Relaxed);
        entry.active_connections.fetch_add(1, Ordering::Relaxed);
        let _conn_guard = ActiveConnGuard(Arc::clone(&entry));

        if let Err(err) = self.state.ensure_awake(&entry).await {
            return text_response(
                StatusCode::BAD_GATEWAY,
                format!("wt-host wake error: {err}\n"),
            );
        }

        let canonical = host_no_port.eq_ignore_ascii_case(entry.host());
        let browser = BrowserCookies::prepare(&mut req, &entry, canonical);

        // 3. Detect WebSocket upgrade and proxy bidirectionally.
        if is_websocket_upgrade(&req) {
            self.state
                .metrics
                .websocket_upgrades
                .fetch_add(1, Ordering::Relaxed);
            return self
                .handle_websocket_upgrade(req, entry, browser, is_https, incoming_hops)
                .await;
        }

        // 4. Regular HTTP/1.1 or HTTP/2 reverse proxy.
        self.handle_http_proxy(req, entry, browser, is_https, incoming_hops)
            .await
    }

    async fn handle_http_proxy(
        &self,
        mut req: Request<Incoming>,
        entry: Arc<WorktreeEntry>,
        browser: BrowserCookies,
        is_https: bool,
        incoming_hops: u8,
    ) -> Response<ProxyBody> {
        let pq = req
            .uri()
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| PathAndQuery::from_static("/"));

        // Build upstream URI directly from precomputed Authority — zero string formatting!
        // Always speak HTTP/1.1 to the local backend even when the client connected via HTTP/2.
        *req.version_mut() = http::Version::HTTP_11;
        let upstream_uri = match Uri::builder()
            .scheme(Scheme::HTTP)
            .authority(entry.upstream_authority.clone())
            .path_and_query(pq.clone())
            .build()
        {
            Ok(u) => u,
            Err(e) => {
                return text_response(StatusCode::BAD_REQUEST, format!("invalid URI: {e}\n"));
            }
        };
        *req.uri_mut() = upstream_uri;

        // Synchronous request header rewriting.
        self.rewrite_request_headers_fast(
            req.headers_mut(),
            &entry,
            is_https,
            incoming_hops,
        );

        let upstream_resp = match self.client.request(req).await {
            Ok(r) => r,
            Err(err) => {
                if err.is_connect() {
                    let _ = self.state.recover_if_dead(&entry).await;
                }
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

        // Strip HTTP/1.1 hop-by-hop headers when replying over HTTP/2 (RFC 9113 forbids `connection`, `keep-alive`, `transfer-encoding`, `upgrade`).
        if is_https {
            parts.headers.remove(CONNECTION);
            parts.headers.remove("keep-alive");
            parts.headers.remove("transfer-encoding");
            parts.headers.remove(UPGRADE);
        }

        self.rewrite_response_headers(&mut parts, &entry, browser, is_https)
            .await;

        Response::from_parts(parts, body.boxed())
    }

    async fn handle_websocket_upgrade(
        &self,
        mut req: Request<Incoming>,
        entry: Arc<WorktreeEntry>,
        browser: BrowserCookies,
        is_https: bool,
        incoming_hops: u8,
    ) -> Response<ProxyBody> {
        let pq = req
            .uri()
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| PathAndQuery::from_static("/"));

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

        let mut up_req_builder = Request::builder()
            .method(req.method().clone())
            .uri(pq.as_str());
        for (k, v) in req.headers() {
            up_req_builder = up_req_builder.header(k, v);
        }
        let mut up_req = match up_req_builder.body(Full::new(Bytes::new())) {
            Ok(r) => r,
            Err(e) => {
                return text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("ws build err: {e}\n"),
                );
            }
        };

        self.rewrite_request_headers_fast(
            up_req.headers_mut(),
            &entry,
            is_https,
            incoming_hops,
        );

        let mut up_resp = match sender.send_request(up_req).await {
            Ok(r) => r,
            Err(e) => {
                return text_response(StatusCode::BAD_GATEWAY, format!("ws upstream err: {e}\n"));
            }
        };

        let upstream_upgrade = hyper::upgrade::on(&mut up_resp);
        let (mut parts, body) = up_resp.into_parts();
        self.rewrite_response_headers(&mut parts, &entry, browser, is_https)
            .await;
        if parts.status != StatusCode::SWITCHING_PROTOCOLS {
            return Response::from_parts(parts, body.boxed());
        }

        let client_upgrade = hyper::upgrade::on(&mut req);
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

        Response::from_parts(parts, empty_body())
    }

    #[inline]
    fn rewrite_request_headers_fast(
        &self,
        headers: &mut http::HeaderMap,
        entry: &WorktreeEntry,
        is_https: bool,
        incoming_hops: u8,
    ) {
        let active_public_str = if is_https {
            entry
                .https_origin_str
                .as_deref()
                .unwrap_or(&entry.public_origin_str)
        } else {
            &entry.public_origin_str
        };
        let active_public_hv = if is_https {
            entry
                .https_origin_hv
                .as_ref()
                .unwrap_or(&entry.public_origin_hv)
        } else {
            &entry.public_origin_hv
        };

        if entry.spoof_localhost {
            headers.insert(HOST, entry.virtual_host_hv.clone());
            headers.insert(HDR_X_FORWARDED_HOST.clone(), entry.virtual_host_hv.clone());
            headers.insert(HDR_X_FORWARDED_PROTO.clone(), HV_HTTP.clone());

            if let Some(orig) = headers.get(ORIGIN).and_then(|v| v.to_str().ok()) {
                if matches_public_origin(
                    orig,
                    &entry.public_origin_str,
                    entry.https_origin_str.as_deref(),
                    &entry.host_str,
                ) {
                    headers.insert(ORIGIN, entry.virtual_origin_hv.clone());
                }
            }

            if let Some(referer) = headers.get(REFERER).and_then(|v| v.to_str().ok()) {
                let matched_rest = strip_origin_prefix(referer, active_public_str)
                    .or_else(|| strip_origin_prefix(referer, &entry.public_origin_str))
                    .or_else(|| {
                        entry
                            .https_origin_str
                            .as_deref()
                            .and_then(|hs| strip_origin_prefix(referer, hs))
                    });
                if let Some(rest) = matched_rest {
                    let mut rewritten =
                        String::with_capacity(entry.virtual_origin_str.len() + rest.len());
                    rewritten.push_str(&entry.virtual_origin_str);
                    rewritten.push_str(rest);
                    if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                        headers.insert(REFERER, hv);
                    }
                }
            }
        }

        headers.insert(HDR_X_WT_WORKTREE.clone(), entry.worktree_name_hv.clone());
        headers.insert(HDR_X_WT_PUBLIC_ORIGIN.clone(), active_public_hv.clone());
        let next_hops = (incoming_hops + 1).min(MAX_PROXY_HOPS) as usize;
        headers.insert(HDR_X_WT_HOPS.clone(), HV_HOPS[next_hops].clone());
    }

    async fn rewrite_response_headers(
        &self,
        parts: &mut http::response::Parts,
        entry: &WorktreeEntry,
        browser: BrowserCookies,
        is_https: bool,
    ) {
        let active_public_str = if is_https {
            entry
                .https_origin_str
                .as_deref()
                .unwrap_or(&entry.public_origin_str)
        } else {
            &entry.public_origin_str
        };
        let active_public_hv = if is_https {
            entry
                .https_origin_hv
                .as_ref()
                .unwrap_or(&entry.public_origin_hv)
        } else {
            &entry.public_origin_hv
        };

        // 1. Inspect / rewrite Location header ONLY on 3xx responses.
        if parts.status.is_redirection() {
            if let Some(loc_raw) = parts
                .headers
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
            {
                let is_oauth_init = self.state.oauth_router.lock().await.maybe_record_redirect(
                    &entry.name,
                    active_public_str,
                    &loc_raw,
                    self.state.proxy_port,
                );

                if !is_oauth_init {
                    let rewritten = rewrite_location(
                        &loc_raw,
                        &entry.virtual_origin_str,
                        entry.virtual_port,
                        entry.real_port,
                        active_public_str,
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
        {
            if acao.eq_ignore_ascii_case(&entry.virtual_origin_str) {
                parts
                    .headers
                    .insert(ACCESS_CONTROL_ALLOW_ORIGIN, active_public_hv.clone());
            }
        }

        // A dirty cookie for a different profile must not force a global write lock.
        if !parts.headers.contains_key(SET_COOKIE) && !browser.dirty {
            return;
        }

        let id = browser.id.unwrap_or_else(|| {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).expect("browser cookie randomness");
            u128::from_ne_bytes(bytes)
        });
        let mut graph = self.state.cookie_graph.write().await;
        let mut outgoing = Vec::new();
        let mut emitted = HashSet::new();
        let mut affected = HashSet::new();
        for value in parts.headers.get_all(SET_COOKIE) {
            let Ok(raw) = value.to_str() else { continue };
            if let Some((sanitized, names)) =
                graph.ingest_set_cookie_with_affected(&entry.name, id, raw)
            {
                emitted.insert(sanitized.split_once('=').unwrap().0.to_string());
                outgoing.push(sanitized);
                affected.extend(names);
            }
        }
        parts.headers.remove(SET_COOKIE);
        if browser.dirty {
            outgoing.extend(graph.drain_dirty_set_cookies(&entry.name, id, &emitted));
            affected.insert(entry.name.clone());
        }
        self.state
            .refresh_jar_views_with_graph(&graph, id, &affected);
        drop(graph);

        if !emitted.is_empty() {
            self.state.mark_persist_dirty();
            if browser.id.is_none() {
                let mut marker =
                    format!("{BROWSER_COOKIE}={id:032x}; Path=/; HttpOnly; SameSite=Lax");
                if browser.canonical {
                    marker.push_str(&format!("; Domain={}.{}", entry.repo, self.state.tld));
                }
                outgoing.push(marker);
            }
        }
        for sc in outgoing {
            if let Ok(hv) = HeaderValue::from_str(&sc) {
                parts.headers.append(SET_COOKIE, hv);
            }
        }
    }

    async fn render_directory_page(
        &self,
        status: StatusCode,
        unknown_host: Option<&str>,
        carry_pq: &str,
        prefer_https: bool,
    ) -> Response<ProxyBody> {
        let snap = self.state.status_snapshot().await;
        let suffix = if carry_pq.is_empty() || carry_pq == "/" {
            ""
        } else {
            carry_pq
        };
        let suffix_esc = escape_html(suffix);

        let mut rows = String::new();
        for wt in &snap.worktrees {
            let base = if prefer_https {
                wt.https_url.as_deref().unwrap_or(&wt.public_url)
            } else {
                &wt.public_url
            };
            let href = format!("{}{}", escape_html(base), suffix_esc);
            let https_badge = wt
                .https_url
                .as_deref()
                .filter(|_| !prefer_https)
                .map(|u| {
                    format!(
                        " <a class=\"pill\" href=\"{}{}\">https</a>",
                        escape_html(u),
                        suffix_esc
                    )
                })
                .unwrap_or_default();
            let peers = if wt.cookie_peers.is_empty() {
                "isolated".to_string()
            } else {
                escape_html(&wt.cookie_peers.join(", "))
            };
            let st_label = format!("{:?}", wt.status).to_lowercase();
            rows.push_str(&format!(
                "<tr data-host=\"{host_l}\"><td><a class=\"host\" href=\"{href}\">{host}</a>{https_badge}</td><td><span class=\"st st-{st}\">{st}</span></td><td class=\"mono\">:{vp} &rarr; :{rp}</td><td class=\"muted\">{peers}</td></tr>",
                host_l = escape_html(&wt.host.to_ascii_lowercase()),
                href = href,
                host = escape_html(&wt.host),
                https_badge = https_badge,
                st = st_label,
                vp = wt.virtual_port,
                rp = wt.real_port,
                peers = peers
            ));
        }
        if rows.is_empty() {
            rows.push_str("<tr><td colspan=\"4\" class=\"muted\">No worktrees registered. Run <code>wt-host</code> or <code>wt-host run -- pnpm dev</code> in any worktree.</td></tr>");
        }

        let heading = match unknown_host {
            Some(h) => format!(
                "<h1>Route not found</h1><p class=\"lead\">No worktree matches <code>{}</code>. Pick an active worktree below:</p>",
                escape_html(h)
            ),
            None => "<h1>wt-host</h1>".to_string(),
        };
        let carry_note = if !suffix.is_empty() {
            format!(
                "<p class=\"carry\">Links preserve path: <code>{}</code></p>",
                suffix_esc
            )
        } else {
            String::new()
        };
        let (filter_html, filter_script) = if snap.worktrees.len() > 5 {
            (
                "<div class=\"filter\"><input id=\"q\" type=\"search\" placeholder=\"Filter worktrees...\" autocomplete=\"off\"></div>",
                "<script>(function(){var i=document.getElementById('q');if(!i)return;var rows=document.querySelectorAll('tbody tr[data-host]');i.addEventListener('input',function(){var q=i.value.trim().toLowerCase();rows.forEach(function(r){r.hidden=r.getAttribute('data-host').indexOf(q)===-1;});});})();</script>",
            )
        } else {
            ("", "")
        };

        let html = format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>wt-host</title>\
            <style>:root{{--bg:#fff;--fg:#111;--muted:#666;--border:#e5e5e5;--surface:#fafafa;--accent:#0b57d0;--ok:#137333;--sleep:#9a6700}}@media(prefers-color-scheme:dark){{:root{{--bg:#0b0b0c;--fg:#ececef;--muted:#8e8e93;--border:#26262a;--surface:#141417;--accent:#58a6ff;--ok:#3fb950;--sleep:#d29922}}}}\
            *{{box-sizing:border-box}}body{{margin:0;background:var(--bg);color:var(--fg);font:14px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif}}\
            main{{max-width:920px;margin:48px auto;padding:0 20px}}h1{{font-size:20px;margin:0 0 6px;letter-spacing:-.01em}}\
            .meta,.lead,.carry{{color:var(--muted);margin:4px 0 12px}}.carry code,.lead code,.meta code{{color:var(--fg);background:var(--surface);padding:2px 6px;border-radius:4px;border:1px solid var(--border);font:12px ui-monospace,SFMono-Regular,Menlo,monospace}}\
            .filter{{margin:14px 0}}.filter input{{width:100%;max-width:340px;padding:8px 10px;border:1px solid var(--border);border-radius:6px;background:var(--surface);color:var(--fg);font-size:13px}}\
            table{{width:100%;border-collapse:collapse;margin-top:12px;border:1px solid var(--border);border-radius:8px;overflow:hidden}}th,td{{text-align:left;padding:10px 12px;border-bottom:1px solid var(--border)}}th{{font-size:12px;text-transform:uppercase;letter-spacing:.04em;color:var(--muted);background:var(--surface)}}tr:last-child td{{border-bottom:none}}\
            a{{color:var(--accent);text-decoration:none}}a:hover{{text-decoration:underline}}.host{{font-weight:500}}.mono{{font:12.5px ui-monospace,SFMono-Regular,Menlo,monospace}}.muted{{color:var(--muted)}}\
            .pill{{margin-left:6px;font-size:11px;padding:1px 6px;border:1px solid var(--border);border-radius:999px;color:var(--muted)}}\
            .st{{font-size:12px;font-weight:500}}.st-running,.st-external{{color:var(--ok)}}.st-sleeping,.st-waking{{color:var(--sleep)}}</style></head><body><main>\
            {heading}<p class=\"meta\">Proxy <code>:{port}</code> &middot; TLD <code>.{tld}</code> &middot; Control <code>{ctrl}</code> &middot; <a href=\"/__wt/status\">/__wt/status</a></p>\
            {carry_note}{filter_html}\
            <table><thead><tr><th>Worktree</th><th>Status</th><th>Port Map</th><th>Cookie Peers</th></tr></thead><tbody>{rows}</tbody></table>\
            </main>{filter_script}</body></html>",
            heading = heading,
            port = snap.proxy_port,
            tld = escape_html(&snap.tld),
            ctrl = escape_html(&snap.control_url),
            carry_note = carry_note,
            filter_html = filter_html,
            rows = rows,
            filter_script = filter_script,
        );
        Response::builder()
            .status(status)
            .header("content-type", "text/html; charset=utf-8")
            .body(full_body(html))
            .unwrap()
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

struct ActiveConnGuard(Arc<WorktreeEntry>);
impl Drop for ActiveConnGuard {
    #[inline]
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::Relaxed);
        self.0.touch();
    }
}

#[inline]
fn is_bare_localhost_ci(host_no_port: &str) -> bool {
    host_no_port.is_empty()
        || host_no_port.eq_ignore_ascii_case("localhost")
        || host_no_port == "127.0.0.1"
        || host_no_port == "::1"
}

#[inline]
fn matches_public_origin(
    origin: &str,
    public_origin: &str,
    https_origin: Option<&str>,
    host: &str,
) -> bool {
    if origin.eq_ignore_ascii_case(public_origin) {
        return true;
    }
    if let Some(ho) = https_origin {
        if origin.eq_ignore_ascii_case(ho) {
            return true;
        }
    }
    if let Some(rest) = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
    {
        return rest.eq_ignore_ascii_case(host);
    }
    false
}

#[inline]
fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    // Fast-path: check `Upgrade` header first (absent on 99.9% of HTTP requests).
    let Some(up) = req.headers().get(UPGRADE) else {
        return false;
    };
    let has_ws = up
        .to_str()
        .map(|s| s.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if !has_ws {
        return false;
    }
    req.headers()
        .get(CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().contains("upgrade"))
        .unwrap_or(false)
}

#[inline]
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
) -> Option<String> {
    if let Some(rest) = strip_origin_prefix(loc, virtual_origin) {
        return Some(format!("{public_origin}{rest}"));
    }
    let local_origins = [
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
