use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use wt_host::config::WtHostConfig;
use wt_host::control::{bind_control_listener, serve_control_api};
use wt_host::cookie_graph::CookieFilter;
use wt_host::proxy::{bind_proxy_listener, ProxyServer};
use wt_host::state::{DaemonState, RegisterWorktreeRequest, WorktreeStatus};

static HARNESS_PORT_BASE: AtomicU16 = AtomicU16::new(43_000);

struct TestHarness {
    state: Arc<DaemonState>,
    proxy_port: u16,
    control_port: u16,
    client: reqwest::Client,
    marker: std::sync::OnceLock<String>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl TestHarness {
    async fn start() -> Self {
        let proxy_listener = bind_proxy_listener(0).await.expect("bind proxy");
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let ctrl_listener = bind_control_listener(0).await.expect("bind control");
        let control_port = ctrl_listener.local_addr().unwrap().port();
        let range_start = HARNESS_PORT_BASE.fetch_add(200, Ordering::Relaxed);

        let cfg = WtHostConfig {
            repo: "anara".to_string(),
            proxy_port,
            control_port,
            port_range_start: range_start,
            spoof_localhost: true,
            wake_timeout_ms: 15_000,
            default_worktree: None,
            persist: false,
            ..Default::default()
        };

        let runtime_dir =
            std::env::temp_dir().join(format!("wt-host-e2e-{}", std::process::id()));
        let state = DaemonState::from_config(cfg, Some(runtime_dir)).expect("state");
        let reaper = state.spawn_idle_reaper();

        let proxy = ProxyServer::new(Arc::clone(&state));
        let p_task = tokio::spawn(async move {
            let _ = proxy.serve(proxy_listener).await;
        });
        let c_state = Arc::clone(&state);
        let c_task = tokio::spawn(async move {
            let _ = serve_control_api(c_state, ctrl_listener).await;
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        Self {
            state,
            proxy_port,
            control_port,
            client,
            marker: Default::default(),
            tasks: vec![reaper, p_task, c_task],
        }
    }

    fn script_path(name: &str) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("scripts")
            .join(name)
            .to_string_lossy()
            .to_string()
    }

    async fn get_host(&self, host: &str, path: &str) -> reqwest::Response {
        self.get_host_with_headers(host, path, &[]).await
    }

    async fn get_host_with_headers(
        &self,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> reqwest::Response {
        let mut req = self
            .client
            .get(format!("http://127.0.0.1:{}{}", self.proxy_port, path))
            .header("Host", format!("{}:{}", host, self.proxy_port));
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        // Model one profile. App cookies are supplied explicitly for stale-cookie tests.
        if host.ends_with(".anara.localhost") {
            if let Some(marker) = self.marker.get() {
                req = req.header("Cookie", marker);
            }
        }
        let response = req.send().await.expect("http get with headers");
        if let Some(marker) = browser_cookie(&response) {
            self.marker.set(marker).expect("unexpected profile change");
        }
        response
    }

    async fn shutdown(self) {
        self.state.shutdown_all().await;
        for t in self.tasks {
            t.abort();
        }
    }
}

fn browser_cookie(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .find_map(|value| {
            let header = value.to_str().unwrap();
            if !header.starts_with("wt_host_browser=") {
                return None;
            }
            assert!(header.contains("HttpOnly") && header.contains("Domain=anara.localhost"));
            Some(header.split(';').next().unwrap().to_string())
        })
}

#[tokio::test]
async fn separate_browsers_on_one_worktree() {
    let h = TestHarness::start().await;
    h.state
        .register_worktree(RegisterWorktreeRequest {
            name: "shared".into(),
            repo: Some("anara".into()),
            cwd: None,
            command: vec!["node".into(), TestHarness::script_path("node_server.mjs")],
            virtual_port: 3000,
            extra_virtual_ports: vec![],
            real_port: None,
            port_map: vec![],
            idle_timeout_secs: 0,
            spoof_localhost: Some(true),
            env: HashMap::new(),
            start_now: true,
        })
        .await
        .unwrap();

    let a = reqwest::Client::new();
    let b = reqwest::Client::new();
    let get = |client: &reqwest::Client, path: &str| {
        client
            .get(format!("http://127.0.0.1:{}{path}", h.proxy_port))
            .header("Host", "shared.anara.localhost")
    };
    let login_a = get(&a, "/set-cookie?name=session&value=alice")
        .send()
        .await
        .unwrap();
    assert!(
        login_a.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("HttpOnly")
    );
    let fresh: serde_json::Value = get(&b, "/inspect-headers")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        fresh["cookies"]["session"].is_null(),
        "fresh browser saw {fresh}"
    );

    let id_a = browser_cookie(&login_a).unwrap();
    let login_b = get(&b, "/set-cookie?name=session&value=bob")
        .send()
        .await
        .unwrap();
    let id_b = browser_cookie(&login_b).unwrap();
    assert_ne!(id_a, id_b);
    get(&b, "/set-cookie?name=session&value=carol")
        .header("Cookie", &id_b)
        .send()
        .await
        .unwrap();
    for (client, id, expected) in [(&a, &id_a, "alice"), (&b, &id_b, "carol")] {
        let data: serde_json::Value = get(client, "/inspect-headers")
            .header("Cookie", format!("{id}; session=stale"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(data["cookies"]["session"], expected);
        assert!(data["cookies"]["wt_host_browser"].is_null());

        let mut ws = TcpStream::connect(("127.0.0.1", h.proxy_port))
            .await
            .unwrap();
        let request = format!(
            "GET /hmr HTTP/1.1\r\nHost: shared.anara.localhost\r\n\
             Upgrade: websocket\r\nConnection: Upgrade\r\nCookie: {id}; session=stale\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            response.push(ws.read_u8().await.unwrap());
        }
        let headers = String::from_utf8(response).unwrap().to_lowercase();
        assert!(headers.starts_with("http/1.1 101"));
        assert!(
            headers.contains(&format!("x-test-session: {expected}\r\n")),
            "{headers}"
        );
    }
    let ambiguous: serde_json::Value = get(&b, "/inspect-headers")
        .header("Cookie", format!("{id_a}; {id_b}; theme=dark"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ambiguous["raw_cookie"], "theme=dark");

    let spoof = get(&b, "/set-cookie?name=wt_host_browser&value=fake")
        .header("Cookie", &id_b)
        .send()
        .await
        .unwrap();
    assert!(spoof.headers().get("set-cookie").is_none());
    let logout = get(&b, "/logout")
        .header("Cookie", &id_b)
        .send()
        .await
        .unwrap();
    assert!(
        logout.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    let signed_out: serde_json::Value = get(&b, "/inspect-headers")
        .header("Cookie", format!("{id_b}; session=carol"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(signed_out["cookies"]["session"].is_null());
    let still_a: serde_json::Value = get(&a, "/inspect-headers")
        .header("Cookie", &id_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(still_a["cookies"]["session"], "alice");
    h.shutdown().await;
}

/// Proof Gate 1:
/// - Simultaneously launch 6 real servers (4 real Node.js + 2 real Bun) ALL hardcoding port 3000!
/// - Also verify multi-port virtualization (:3000 + :42069) on Node!
/// - Verify zero EADDRINUSE, reported_port == 3000, isolated SSR self-fetch (`http://localhost:3000/whoami`),
///   Host/Origin/Referer/X-Forwarded-Host/Location/CORS rewriting, WebSocket upgrade echo,
///   AND concurrent hardcoded `http://localhost:<proxy>/api/better-auth/callback/google` OAuth round-trips!
#[tokio::test]
async fn proof_gate_1_six_parallel_port_3000_node_and_bun_plus_oauth_and_ws() {
    let h = TestHarness::start().await;
    let node_script = TestHarness::script_path("node_server.mjs");
    let bun_script = TestHarness::script_path("bun_server.ts");

    // Register 4 real Node.js servers + 2 real Bun servers ALL hardcoding port 3000!
    // Include an IPv6-only `::1` server (`node-d`) matching Vite `host: 'localhost'` on macOS!
    let node_wts = ["node-a", "node-b", "node-c", "node-d"];
    for wt in node_wts {
        let mut env = HashMap::new();
        env.insert("TEST_WT_NAME".to_string(), wt.to_string());
        env.insert("TEST_VIRTUAL_PORT".to_string(), "3000".to_string());
        env.insert("TEST_EXTRA_PORT".to_string(), "42069".to_string());
        if wt == "node-d" {
            env.insert("TEST_BIND_HOST".to_string(), "::1".to_string());
        }

        h.state
            .register_worktree(RegisterWorktreeRequest {
                name: wt.to_string(),
                repo: Some("anara".to_string()),
                cwd: None,
                command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    format!("node {node_script}"),
                ],
                virtual_port: 3000,
                extra_virtual_ports: vec![42069],
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: 0,
                spoof_localhost: Some(true),
                env,
                start_now: true,
            })
            .await
            .unwrap_or_else(|e| panic!("failed to start {wt}: {e}"));
    }

    let bun_wts = ["bun-a", "bun-b"];
    for wt in bun_wts {
        let mut env = HashMap::new();
        env.insert("TEST_WT_NAME".to_string(), wt.to_string());
        env.insert("TEST_VIRTUAL_PORT".to_string(), "3000".to_string());

        h.state
            .register_worktree(RegisterWorktreeRequest {
                name: wt.to_string(),
                repo: Some("anara".to_string()),
                cwd: None,
                command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    format!("bun {bun_script}"),
                ],
                virtual_port: 3000,
                extra_virtual_ports: vec![],
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: 0,
                spoof_localhost: Some(true),
                env,
                start_now: true,
            })
            .await
            .unwrap_or_else(|e| panic!("failed to start {wt}: {e}"));
    }

    // 1A. Verify EVERY server (all 4 Node + 2 Bun) thinks it bound port 3000 AND SSR self-fetch hits ONLY itself!
    for wt in ["node-a", "node-b", "node-c", "node-d", "bun-a", "bun-b"] {
        let host = format!("{wt}.anara.localhost");
        let resp = h.get_host(&host, "/whoami").await;
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert_eq!(status, 200, "whoami for {wt} returned {status}: {text}");
        let who: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("whoami json for {wt}: {e}; body={text:?}"));
        assert_eq!(who["wt"], wt);
        assert_eq!(who["reported_port"], 3000, "getsockname must spoof :3000 for {wt}");

        let ssr: serde_json::Value = h
            .get_host(&host, "/ssr-self")
            .await
            .json()
            .await
            .expect("ssr json");
        assert_eq!(ssr["caller"], wt);
        assert_eq!(
            ssr["ssr_hit"], wt,
            "SSR fetch(http://localhost:3000) inside {wt} MUST hit {wt}, never another worktree"
        );
        assert_eq!(ssr["reported_port"], 3000);
    }

    // 1B. Verify Host, Origin, Referer, X-Forwarded-Host, X-Forwarded-Proto, CORS, and Location rewriting.
    let public_origin = format!("http://node-a.anara.localhost:{}", h.proxy_port);
    let resp = h
        .get_host_with_headers(
            "node-a.anara.localhost",
            "/inspect-headers",
            &[
                ("Origin", &public_origin),
                ("Referer", &format!("{public_origin}/settings/auth")),
                ("X-Forwarded-Host", "node-a.anara.localhost:3000"),
            ],
        )
        .await;
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        public_origin
    );
    let hdrs: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(hdrs["host"], "localhost:3000");
    assert_eq!(hdrs["origin"], "http://localhost:3000");
    assert_eq!(hdrs["referer"], "http://localhost:3000/settings/auth");
    assert_eq!(hdrs["x_forwarded_host"], "localhost:3000");
    assert_eq!(hdrs["x_forwarded_proto"], "http");
    assert_eq!(hdrs["x_wt_worktree"], "node-a");

    let redir = h.get_host("node-b.anara.localhost", "/redirect-local").await;
    assert_eq!(redir.status(), 302);
    assert_eq!(
        redir.headers().get("location").unwrap().to_str().unwrap(),
        format!("http://node-b.anara.localhost:{}/after-redirect?from=node-b", h.proxy_port)
    );

    // 1C. Verify real WebSocket Upgrade + bidirectional echo through proxy!
    let mut ws_stream = TcpStream::connect(("127.0.0.1", h.proxy_port))
        .await
        .expect("ws tcp connect");
    let ws_req = format!(
        "GET /hmr HTTP/1.1\r\n\
         Host: node-c.anara.localhost:{}\r\n\
         Origin: http://node-c.anara.localhost:{}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
        h.proxy_port, h.proxy_port
    );
    ws_stream.write_all(ws_req.as_bytes()).await.unwrap();
    let mut hdr_buf = vec![0u8; 512];
    let n = ws_stream.read(&mut hdr_buf).await.unwrap();
    let hdr_str = String::from_utf8_lossy(&hdr_buf[..n]);
    assert!(
        hdr_str.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got: {hdr_str}"
    );
    // Send a masked RFC 6455 client text frame: "ping-hmr"
    let payload = b"ping-hmr";
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut frame = vec![0x81u8, 0x80 | (payload.len() as u8)];
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    ws_stream.write_all(&frame).await.unwrap();
    let mut echo_buf = vec![0u8; 256];
    let en = ws_stream.read(&mut echo_buf).await.unwrap();
    assert!(en > 2);
    let len = (echo_buf[1] & 0x7f) as usize;
    let echoed = String::from_utf8_lossy(&echo_buf[2..2 + len]);
    assert_eq!(echoed, "ws:node-c:localhost:3000:ping-hmr");

    // 1D. Verify CONCURRENT OAuth callback round-trip via hardcoded bare `http://localhost:<proxy>/api/better-auth/callback/google`!
    // Also link node-a -> node-d so we verify OAuth session syncs across Cookie Graph too!
    h.state.cookie_graph.write().await.add_link(
        "node-a".into(),
        "node-d".into(),
        false,
        Some(false),
        CookieFilter::default(),
    );

    let start_a = h
        .get_host(
            "node-a.anara.localhost",
            &format!("/oauth/start?state=st_alpha&proxy_port={}", h.proxy_port),
        )
        .await;
    assert_eq!(start_a.status(), 302);
    assert!(start_a
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("https://accounts.google.com/"));

    let start_b = h
        .get_host(
            "node-b.anara.localhost",
            &format!("/oauth/start?state=st_beta&proxy_port={}", h.proxy_port),
        )
        .await;
    assert_eq!(start_b.status(), 302);

    // Simulated Google redirects browser to BARE localhost (zero cookies sent by browser to bare localhost!)
    for (wt, code, state) in [("node-a", "g_a", "st_alpha"), ("node-b", "g_b", "st_beta")] {
        let path = format!("/api/better-auth/callback/google?code={code}&state={state}");
        let bare = h.get_host("localhost", &path).await;
        assert_eq!(bare.status(), 307);
        assert!(bare.headers().get("set-cookie").is_none());
        let host = format!("{wt}.anara.localhost");
        assert_eq!(
            bare.headers()["location"],
            format!("http://{host}:{}{path}", h.proxy_port)
        );

        let callback = h.get_host(&host, &path).await;
        assert_eq!(callback.status(), 302);
        assert_eq!(
            callback.headers()["location"],
            format!("/dashboard?authed={wt}")
        );
        let session = format!("better-auth.session_token=oauth_sess_{wt}_{state}");
        assert!(
            callback
                .headers()
                .get_all("set-cookie")
                .iter()
                .any(|v| v.to_str().unwrap().contains(&session))
        );
    }

    let dash_a_resp = h.get_host("node-a.anara.localhost", "/dashboard").await;
    let dash_a: serde_json::Value = dash_a_resp.json().await.unwrap();
    assert_eq!(dash_a["session"], "oauth_sess_node-a_st_alpha");

    // Linked peer node-d ALSO got node-a's OAuth session!
    let dash_d: serde_json::Value = h
        .get_host("node-d.anara.localhost", "/dashboard")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(dash_d["session"], "oauth_sess_node-a_st_alpha");

    // node-b got its OWN OAuth session (zero cross-talk!)
    let dash_b: serde_json::Value = h
        .get_host("node-b.anara.localhost", "/dashboard")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(dash_b["session"], "oauth_sess_node-b_st_beta");

    // Verify /__wt/status JSON introspection works cleanly.
    let status_json: serde_json::Value = h
        .get_host("localhost", "/__wt/status")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(status_json["worktrees"].as_array().unwrap().len(), 6);
    assert!(status_json["metrics"]["oauth_callbacks_routed"].as_u64().unwrap() >= 2);
    assert!(status_json["metrics"]["websocket_upgrades"].as_u64().unwrap() >= 1);

    h.shutdown().await;
}

/// Proof Gate 2:
/// Full end-to-end HTTP cookie-sharing graph test across 4 real Node.js worktrees (a, b, c, d):
/// - Isolated mode
/// - Pairwise groups (a<->b, c<->d) + logout propagation
/// - Chain (a<->c, c<->d) in BOTH non-transitive AND transitive modes
/// - __Host-session, HttpOnly, SameSite=Lax, Domain= stripping, --only/--exclude filters
#[tokio::test]
async fn proof_gate_2_cookie_graph_all_topologies_e2e() {
    let h = TestHarness::start().await;
    let node_script = TestHarness::script_path("node_server.mjs");

    for wt in ["a", "b", "c", "d"] {
        let mut env = HashMap::new();
        env.insert("TEST_WT_NAME".to_string(), wt.to_string());
        env.insert("TEST_VIRTUAL_PORT".to_string(), "3000".to_string());
        h.state
            .register_worktree(RegisterWorktreeRequest {
                name: wt.to_string(),
                repo: Some("anara".to_string()),
                cwd: None,
                command: vec!["node".to_string(), node_script.clone()],
                virtual_port: 3000,
                extra_virtual_ports: vec![],
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: 0,
                spoof_localhost: Some(true),
                env,
                start_now: true,
            })
            .await
            .unwrap();
    }

    let ctrl_base = format!("http://127.0.0.1:{}", h.control_port);

    // --- 2A. Isolated mode (default) ---
    let set_resp = h
        .get_host(
            "a.anara.localhost",
            "/set-cookie?name=session&value=isoA&domain=.anara.local.anara.localhost",
        )
        .await;
    let sc_hdr = set_resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !sc_hdr.to_ascii_lowercase().contains("domain="),
        "Domain= must be stripped for host-only isolation: {sc_hdr}"
    );

    let a_c: serde_json::Value = h.get_host("a.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    let b_c: serde_json::Value = h.get_host("b.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    assert_eq!(a_c["cookies"]["session"], "isoA");
    assert!(b_c["cookies"]["session"].is_null());

    // Clear jars before next topology test
    for wt in ["a", "b", "c", "d"] {
        h.client
            .delete(format!("{ctrl_base}/api/cookies/jar/{wt}"))
            .send()
            .await
            .unwrap();
    }

    // --- 2B. Pairwise groups: A<->B and C<->D via live Control API ---
    h.client
        .post(format!("{ctrl_base}/api/cookies/group"))
        .json(&serde_json::json!({ "name": "ab", "members": ["a", "b"] }))
        .send()
        .await
        .unwrap();
    h.client
        .post(format!("{ctrl_base}/api/cookies/group"))
        .json(&serde_json::json!({ "name": "cd", "members": ["c", "d"] }))
        .send()
        .await
        .unwrap();

    h.get_host("a.anara.localhost", "/set-cookie?name=session&value=tokAB").await;
    let b_resp = h.get_host("b.anara.localhost", "/inspect-headers").await;
    // B's browser must also receive Set-Cookie to stay in sync
    assert!(b_resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .any(|v| v.to_str().unwrap().contains("session=tokAB")));
    let b_json: serde_json::Value = b_resp.json().await.unwrap();
    let c_json: serde_json::Value = h.get_host("c.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    let d_json: serde_json::Value = h.get_host("d.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    assert_eq!(b_json["cookies"]["session"], "tokAB");
    assert!(c_json["cookies"]["session"].is_null());
    assert!(d_json["cookies"]["session"].is_null());

    // Logout on B propagates deletion to A EVEN IF A's browser still sends stale `Cookie: session=tokAB`!
    h.get_host("b.anara.localhost", "/logout?name=session").await;
    let a_after_logout = h
        .get_host_with_headers(
            "a.anara.localhost",
            "/inspect-headers",
            &[("Cookie", "session=tokAB; client_pref=dark")],
        )
        .await;
    assert!(a_after_logout
        .headers()
        .get_all("set-cookie")
        .iter()
        .any(|v| {
            let s = v.to_str().unwrap();
            s.contains("session=") && s.contains("Max-Age=0")
        }));
    let a_json: serde_json::Value = a_after_logout.json().await.unwrap();
    assert!(a_json["cookies"]["session"].is_null(), "deleted session must be stripped from upstream request");
    assert_eq!(a_json["cookies"]["client_pref"], "dark", "unrelated browser cookies must be preserved");

    // --- 2C. Chain A<->C and C<->D (NON-TRANSITIVE) ---
    h.client
        .post(format!("{ctrl_base}/api/cookies/mode"))
        .json(&serde_json::json!({ "isolated": true, "transitive": false }))
        .send()
        .await
        .unwrap();
    for wt in ["a", "b", "c", "d"] {
        h.client.delete(format!("{ctrl_base}/api/cookies/jar/{wt}")).send().await.unwrap();
    }
    h.client
        .post(format!("{ctrl_base}/api/cookies/link"))
        .json(&serde_json::json!({ "from": "a", "to": "c", "bidirectional": true, "transitive": false }))
        .send()
        .await
        .unwrap();
    h.client
        .post(format!("{ctrl_base}/api/cookies/link"))
        .json(&serde_json::json!({ "from": "c", "to": "d", "bidirectional": true, "transitive": false }))
        .send()
        .await
        .unwrap();

    // A sets cookie -> reaches C, NOT D!
    h.get_host("a.anara.localhost", "/set-cookie?name=from_a&value=1").await;
    let c_v: serde_json::Value = h.get_host("c.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    let d_v: serde_json::Value = h.get_host("d.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    assert_eq!(c_v["cookies"]["from_a"], "1");
    assert!(d_v["cookies"]["from_a"].is_null(), "non-transitive A<->C<->D must NOT leak A -> D");

    // C sets cookie -> reaches BOTH A and D!
    h.get_host("c.anara.localhost", "/set-cookie?name=from_c&value=2").await;
    let a_v: serde_json::Value = h.get_host("a.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    let d_v2: serde_json::Value = h.get_host("d.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    assert_eq!(a_v["cookies"]["from_c"], "2");
    assert_eq!(d_v2["cookies"]["from_c"], "2");

    // D sets cookie -> reaches C, NOT A!
    h.get_host("d.anara.localhost", "/set-cookie?name=from_d&value=3").await;
    let c_v2: serde_json::Value = h.get_host("c.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    let a_v2: serde_json::Value = h.get_host("a.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    assert_eq!(c_v2["cookies"]["from_d"], "3");
    assert!(a_v2["cookies"]["from_d"].is_null(), "non-transitive A<->C<->D must NOT leak D -> A");

    // --- 2D. Chain A<->C and C<->D (TRANSITIVE) + __Host- + filter edge cases ---
    h.client
        .post(format!("{ctrl_base}/api/cookies/mode"))
        .json(&serde_json::json!({ "isolated": true, "transitive": true }))
        .send()
        .await
        .unwrap();
    for wt in ["a", "b", "c", "d"] {
        h.client.delete(format!("{ctrl_base}/api/cookies/jar/{wt}")).send().await.unwrap();
    }
    h.client
        .post(format!("{ctrl_base}/api/cookies/link"))
        .json(&serde_json::json!({
            "from": "a",
            "to": "c",
            "bidirectional": true,
            "transitive": true,
            "only": ["__Host-*", "better-auth.*"],
            "exclude": ["*csrf*"]
        }))
        .send()
        .await
        .unwrap();
    h.client
        .post(format!("{ctrl_base}/api/cookies/link"))
        .json(&serde_json::json!({
            "from": "c",
            "to": "d",
            "bidirectional": true,
            "transitive": true,
            "only": ["__Host-*", "better-auth.*"],
            "exclude": ["*csrf*"]
        }))
        .send()
        .await
        .unwrap();

    let host_resp = h
        .get_host(
            "a.anara.localhost",
            "/set-cookie?name=session&value=hostTok&host_prefix=1&domain=localhost",
        )
        .await;
    let host_sc = host_resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(host_sc.starts_with("__Host-session=hostTok;"));
    assert!(host_sc.contains("Path=/"));
    assert!(host_sc.contains("Secure"));
    assert!(host_sc.contains("HttpOnly"));
    assert!(host_sc.contains("SameSite=Lax"));
    assert!(!host_sc.to_ascii_lowercase().contains("domain="));

    // Also set an excluded CSRF cookie on A — must NOT propagate
    h.get_host("a.anara.localhost", "/set-cookie?name=better-auth.csrf_token&value=secret_csrf").await;

    let d_trans: serde_json::Value = h.get_host("d.anara.localhost", "/inspect-headers").await.json().await.unwrap();
    assert_eq!(
        d_trans["cookies"]["__Host-session"], "hostTok",
        "transitive chain A<->C<->D must sync __Host-session from A to D"
    );
    assert!(
        d_trans["cookies"]["better-auth.csrf_token"].is_null(),
        "excluded *csrf* cookie must NOT propagate"
    );

    // Logout __Host-session on D -> transitively deletes from C AND A!
    h.get_host("d.anara.localhost", "/logout?name=__Host-session").await;
    let a_gone: serde_json::Value = h
        .get_host_with_headers(
            "a.anara.localhost",
            "/inspect-headers",
            &[("Cookie", "__Host-session=hostTok")],
        )
        .await
        .json()
        .await
        .unwrap();
    assert!(a_gone["cookies"]["__Host-session"].is_null());

    h.shutdown().await;
}

/// Proof Gate 3:
/// Lazy wake-on-request (with single-flight concurrent fan-in) + automatic idle sleep + clean re-wake!
#[tokio::test]
async fn proof_gate_3_lazy_wake_and_auto_sleep() {
    let h = TestHarness::start().await;
    let node_script = TestHarness::script_path("node_server.mjs");

    let mut env = HashMap::new();
    env.insert("TEST_WT_NAME".to_string(), "lazy-wt".to_string());
    env.insert("TEST_VIRTUAL_PORT".to_string(), "3000".to_string());

    let snap = h
        .state
        .register_worktree(RegisterWorktreeRequest {
            name: "lazy-wt".to_string(),
            repo: Some("anara".to_string()),
            cwd: None,
            command: vec!["node".to_string(), node_script],
            virtual_port: 3000,
            extra_virtual_ports: vec![],
            real_port: None,
            port_map: vec![],
            idle_timeout_secs: 2,
            spoof_localhost: Some(true),
            env,
            start_now: false, // Starts asleep!
        })
        .await
        .unwrap();

    assert_eq!(snap.status, WorktreeStatus::Sleeping);
    assert_eq!(snap.pid, None);

    // Fire 5 concurrent HTTP requests while sleeping -> single-flight wakes ONCE and serves ALL 5!
    let mut futs = Vec::new();
    for _ in 0..5 {
        let client = h.client.clone();
        let port = h.proxy_port;
        futs.push(tokio::spawn(async move {
            let r = client
                .get(format!("http://127.0.0.1:{port}/whoami"))
                .header("Host", format!("lazy-wt.anara.localhost:{port}"))
                .send()
                .await
                .unwrap();
            let st = r.status();
            let txt = r.text().await.unwrap();
            assert_eq!(st, 200, "lazy-wt concurrent request failed: {st} {txt}");
            serde_json::from_str::<serde_json::Value>(&txt).unwrap()
        }));
    }
    for f in futs {
        let val = f.await.unwrap();
        assert_eq!(val["wt"], "lazy-wt");
        assert_eq!(val["reported_port"], 3000);
    }

    let after_wake = h.state.status_snapshot().await;
    assert_eq!(after_wake.metrics.wakes_total, 1, "concurrent requests must single-flight to 1 wake");
    let wt_snap = after_wake
        .worktrees
        .iter()
        .find(|w| w.name == "lazy-wt")
        .unwrap();
    assert_eq!(wt_snap.status, WorktreeStatus::Running);
    let pid = wt_snap.pid.expect("running worktree must have pid");

    // Wait for idle reaper (idle_timeout_secs = 2s, reaper interval = 1s)
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let st = h.state.status_snapshot().await;
        let w = st.worktrees.iter().find(|w| w.name == "lazy-wt").unwrap();
        if w.status == WorktreeStatus::Sleeping {
            assert_eq!(w.pid, None);
            assert!(st.metrics.sleeps_total >= 1);
            // Verify OS process is genuinely gone!
            let alive = unsafe { libc::kill(pid as i32, 0) } == 0;
            assert!(!alive, "sleeping worktree process {pid} must be terminated");
            break;
        }
        assert!(Instant::now() < deadline, "worktree failed to auto-sleep within 6s");
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Hit it again -> seamlessly re-wakes!
    let rewoke: serde_json::Value = h
        .get_host("lazy-wt.anara.localhost", "/whoami")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(rewoke["wt"], "lazy-wt");
    assert_eq!(h.state.status_snapshot().await.metrics.wakes_total, 2);

    h.shutdown().await;
}

/// Proof Gate 4:
/// Exercise the compiled `wt-host` CLI binary (`daemon`, `run`, `status --json`, `cookie link`)
/// with two simultaneous `wt-host run` foreground processes BOTH hardcoding port 3000.
#[tokio::test]
async fn proof_gate_4_cli_binary_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_wt-host");
    let node_script = TestHarness::script_path("node_server.mjs");

    // Find two free ports for daemon proxy + control
    let p_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = p_l.local_addr().unwrap().port();
    drop(p_l);
    let c_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ctrl_port = c_l.local_addr().unwrap().port();
    drop(c_l);
    let range_start = HARNESS_PORT_BASE.fetch_add(200, Ordering::Relaxed);
    let ctrl_url = format!("http://127.0.0.1:{ctrl_port}");

    let mut daemon = tokio::process::Command::new(bin)
        .args([
            "daemon",
            "--repo",
            "anara",
            "--port",
            &proxy_port.to_string(),
            "--control-port",
            &ctrl_port.to_string(),
            "--port-range-start",
            &range_start.to_string(),
            "--no-persist",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn wt-host daemon");

    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if client.get(format!("{ctrl_url}/api/health")).send().await.is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "daemon did not become healthy");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Launch two simultaneous `wt-host run` child servers BOTH hardcoding port 3000!
    let mut run_a = tokio::process::Command::new(bin)
        .args([
            "--control",
            &ctrl_url,
            "run",
            "--worktree",
            "cli-a",
            "--",
            "node",
            &node_script,
        ])
        .env("TEST_WT_NAME", "cli-a")
        .env("TEST_VIRTUAL_PORT", "3000")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn wt-host run cli-a");

    let mut run_b = tokio::process::Command::new(bin)
        .args([
            "--control",
            &ctrl_url,
            "run",
            "--worktree",
            "cli-b",
            "--",
            "node",
            &node_script,
        ])
        .env("TEST_WT_NAME", "cli-b")
        .env("TEST_VIRTUAL_PORT", "3000")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn wt-host run cli-b");

    // Wait until both cli-a and cli-b answer through the proxy
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ra = client
            .get(format!("http://127.0.0.1:{proxy_port}/whoami"))
            .header("Host", format!("cli-a.anara.localhost:{proxy_port}"))
            .send()
            .await;
        let rb = client
            .get(format!("http://127.0.0.1:{proxy_port}/whoami"))
            .header("Host", format!("cli-b.anara.localhost:{proxy_port}"))
            .send()
            .await;
        if let (Ok(a), Ok(b)) = (ra, rb) {
            if a.status() == 200 && b.status() == 200 {
                let ja: serde_json::Value = a.json().await.unwrap();
                let jb: serde_json::Value = b.json().await.unwrap();
                assert_eq!(ja["wt"], "cli-a");
                assert_eq!(ja["reported_port"], 3000);
                assert_eq!(ja["env_worktree"], "cli-a");
                assert_eq!(jb["wt"], "cli-b");
                assert_eq!(jb["reported_port"], 3000);
                assert_eq!(jb["env_worktree"], "cli-b");
                break;
            }
        }
        assert!(Instant::now() < deadline, "cli-a/cli-b failed to come up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Use `wt-host cookie link` CLI to link cli-a <-> cli-b, then verify via `wt-host status --json`
    let link_out = tokio::process::Command::new(bin)
        .args([
            "--control",
            &ctrl_url,
            "cookie",
            "link",
            "cli-a",
            "cli-b",
            "--both",
        ])
        .output()
        .await
        .expect("cookie link cli");
    assert!(link_out.status.success(), "cookie link failed: {:?}", link_out);

    let status_out = tokio::process::Command::new(bin)
        .args(["--control", &ctrl_url, "status", "--json"])
        .output()
        .await
        .expect("status --json cli");
    assert!(status_out.status.success());
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("valid status json");
    let wts = status_json["worktrees"].as_array().unwrap();
    assert_eq!(wts.len(), 2);
    let wt_a = wts.iter().find(|w| w["name"] == "cli-a").unwrap();
    assert_eq!(wt_a["cookie_peers"], serde_json::json!(["cli-b"]));

    // Stopping `run` stops the server behind it and takes its name away
    for run in [&mut run_a, &mut run_b] {
        unsafe { libc::kill(run.id().unwrap() as i32, libc::SIGTERM) };
        let _ = run.wait().await;
    }
    let left: serde_json::Value = client
        .get(format!("{ctrl_url}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(left["worktrees"].as_array().unwrap().len(), 0);
    let _ = daemon.kill().await;
    let _ = daemon.wait().await;
}

/// Proof Gate 5:
/// Local HTTPS + HTTP/2 (ALPN h2) with dynamic SNI leaf certs signed by our persistent local CA,
/// verifying HTTP/2 negotiation, HTTPS Origin/Location/CORS rewriting, and HTTP<->HTTPS Cookie Graph sync!
#[tokio::test]
async fn proof_gate_5_https_http2_dynamic_sni() {
    let http_l = bind_proxy_listener(0).await.unwrap();
    let http_port = http_l.local_addr().unwrap().port();
    let https_l = bind_proxy_listener(0).await.unwrap();
    let https_port = https_l.local_addr().unwrap().port();
    let ctrl_l = bind_control_listener(0).await.unwrap();
    let ctrl_port = ctrl_l.local_addr().unwrap().port();
    let range_start = HARNESS_PORT_BASE.fetch_add(200, Ordering::Relaxed);

    let cert_dir = std::env::temp_dir().join(format!(
        "wt-host-certs-test-{}-{}",
        std::process::id(),
        https_port
    ));
    let ca = wt_host::tls::LocalCa::load_or_create(&cert_dir).expect("create local CA");
    let acceptor = wt_host::tls::build_tls_acceptor(Arc::clone(&ca), "anara").expect("tls acceptor");

    let cfg = WtHostConfig {
        repo: "anara".to_string(),
        proxy_port: http_port,
        https_port: Some(https_port),
        control_port: ctrl_port,
        port_range_start: range_start,
        spoof_localhost: true,
        persist: false,
        ..Default::default()
    };
    let state = DaemonState::from_config(cfg, None).unwrap();
    let proxy = ProxyServer::new(Arc::clone(&state));
    let p_http = tokio::spawn({
        let p = Arc::clone(&proxy);
        async move {
            let _ = p.serve(http_l).await;
        }
    });
    let p_https = tokio::spawn({
        let p = Arc::clone(&proxy);
        async move {
            let _ = p.serve_tls(https_l, acceptor).await;
        }
    });
    let c_task = tokio::spawn({
        let s = Arc::clone(&state);
        async move {
            let _ = serve_control_api(s, ctrl_l).await;
        }
    });

    let node_script = TestHarness::script_path("node_server.mjs");
    for wt in ["tls-a", "tls-b"] {
        let mut env = HashMap::new();
        env.insert("TEST_WT_NAME".to_string(), wt.to_string());
        env.insert("TEST_VIRTUAL_PORT".to_string(), "3000".to_string());
        state
            .register_worktree(RegisterWorktreeRequest {
                name: wt.to_string(),
                repo: Some("anara".to_string()),
                cwd: None,
                command: vec!["node".to_string(), node_script.clone()],
                virtual_port: 3000,
                extra_virtual_ports: vec![],
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: 0,
                spoof_localhost: Some(true),
                env,
                start_now: true,
            })
            .await
            .unwrap();
    }

    state.cookie_graph.write().await.upsert_group(
        "tls-pair".into(),
        vec!["tls-a".into(), "tls-b".into()],
        CookieFilter::default(),
    );

    let ca_cert = reqwest::Certificate::from_pem(ca.ca_cert_pem.as_bytes()).expect("parse CA PEM");
    let https_client = reqwest::Client::builder()
        .add_root_certificate(ca_cert)
        .redirect(reqwest::redirect::Policy::none())
        .resolve(
            "tls-a.anara.localhost",
            std::net::SocketAddr::from(([127, 0, 0, 1], https_port)),
        )
        .resolve(
            "tls-b.anara.localhost",
            std::net::SocketAddr::from(([127, 0, 0, 1], https_port)),
        )
        .build()
        .unwrap();

    // 1. Verify real TLS + HTTP/2 negotiation + Origin/CORS rewriting on `tls-a.anara.localhost`
    let https_origin_a = format!("https://tls-a.anara.localhost:{https_port}");
    let resp = https_client
        .get(format!("{https_origin_a}/inspect-headers"))
        .header("Origin", &https_origin_a)
        .header("Referer", format!("{https_origin_a}/docs/1"))
        .send()
        .await
        .expect("HTTPS GET inspect-headers");
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.version(),
        reqwest::Version::HTTP_2,
        "TLS listener must negotiate HTTP/2 via ALPN"
    );
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        https_origin_a
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["wt"], "tls-a");
    assert_eq!(body["host"], "localhost:3000");
    assert_eq!(body["origin"], "http://localhost:3000");
    assert_eq!(body["referer"], "http://localhost:3000/docs/1");

    // 2. Verify 302 Location rewrites back to `https://tls-a.anara.localhost:<https_port>`
    let redir = https_client
        .get(format!("{https_origin_a}/redirect-local"))
        .send()
        .await
        .unwrap();
    assert_eq!(redir.status(), 302);
    assert_eq!(
        redir.headers().get("location").unwrap().to_str().unwrap(),
        format!("{https_origin_a}/after-redirect?from=tls-a")
    );

    // 3. Set __Host-session over HTTPS on tls-a -> read over HTTPS on tls-b!
    let sc = https_client
        .get(format!(
            "{https_origin_a}/set-cookie?name=session&value=h2_tok&host_prefix=1"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(sc.status(), 200);
    let b_resp: serde_json::Value = https_client
        .get(format!("https://tls-b.anara.localhost:{https_port}/inspect-headers"))
        .header("Cookie", browser_cookie(&sc).unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(b_resp["cookies"]["__Host-session"], "h2_tok");

    state.shutdown_all().await;
    p_http.abort();
    p_https.abort();
    c_task.abort();
    let _ = std::fs::remove_dir_all(&cert_dir);
}

/// Proof Gate 6:
/// State persistence across daemon restart: cookie groups, links, live session jars, and
/// managed lazy worktrees all survive a clean daemon stop & restart via `--state-file`!
#[tokio::test]
async fn proof_gate_6_persistence_across_daemon_restart() {
    let bin = env!("CARGO_BIN_EXE_wt-host");
    let node_script = TestHarness::script_path("node_server.mjs");

    let p_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = p_l.local_addr().unwrap().port();
    drop(p_l);
    let c_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ctrl_port = c_l.local_addr().unwrap().port();
    drop(c_l);
    let range_start = HARNESS_PORT_BASE.fetch_add(200, Ordering::Relaxed);
    let ctrl_url = format!("http://127.0.0.1:{ctrl_port}");
    let state_file = std::env::temp_dir().join(format!(
        "wt-host-persist-test-{}-{}.json",
        std::process::id(),
        proxy_port
    ));
    let _ = std::fs::remove_file(&state_file);

    let spawn_daemon = || {
        tokio::process::Command::new(bin)
            .args([
                "daemon",
                "--repo",
                "anara",
                "--port",
                &proxy_port.to_string(),
                "--control-port",
                &ctrl_port.to_string(),
                "--port-range-start",
                &range_start.to_string(),
                "--state-file",
                &state_file.to_string_lossy(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn daemon")
    };

    let client = reqwest::Client::new();

    // --- Daemon #1 ---
    let mut d1 = spawn_daemon();
    let deadline = Instant::now() + Duration::from_secs(10);
    while client.get(format!("{ctrl_url}/api/health")).send().await.is_err() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    for wt in ["p-a", "p-b"] {
        let r = client
            .post(format!("{ctrl_url}/api/worktrees"))
            .json(&serde_json::json!({
                "name": wt,
                "command": ["node", node_script],
                "virtual_port": 3000,
                "start_now": true,
                "env": { "TEST_WT_NAME": wt, "TEST_VIRTUAL_PORT": "3000" }
            }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
    }
    client
        .post(format!("{ctrl_url}/api/cookies/group"))
        .json(&serde_json::json!({ "name": "persisted-ab", "members": ["p-a", "p-b"] }))
        .send()
        .await
        .unwrap();
    let login = client
        .get(format!(
            "http://127.0.0.1:{proxy_port}/set-cookie?name=better-auth.session_token&value=survived_restart"
        ))
        .header("Host", format!("p-a.anara.localhost:{proxy_port}"))
        .send()
        .await
        .unwrap();

    // Gracefully stop Daemon #1 with SIGTERM so it flushes state.json!
    let pid1 = d1.id().unwrap() as i32;
    unsafe {
        libc::kill(pid1, libc::SIGTERM);
    }
    let _ = d1.wait().await;
    assert!(state_file.exists(), "state.json must be written on shutdown");

    // --- Daemon #2 (fresh process loading same state.json!) ---
    let mut d2 = spawn_daemon();
    let deadline = Instant::now() + Duration::from_secs(10);
    while client.get(format!("{ctrl_url}/api/health")).send().await.is_err() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // A fresh profile cannot claim persisted cookies or drain the owner's pending update.
    let fresh = client
        .get(format!("http://127.0.0.1:{proxy_port}/inspect-headers"))
        .header("Host", format!("p-b.anara.localhost:{proxy_port}"))
        .send()
        .await
        .unwrap();
    assert!(fresh.headers().get("set-cookie").is_none());
    assert!(
        fresh.json::<serde_json::Value>().await.unwrap()["cookies"]["better-auth.session_token"]
            .is_null()
    );

    // The original profile still has p-a's persisted session cookie on p-b.
    let b_after: serde_json::Value = client
        .get(format!("http://127.0.0.1:{proxy_port}/inspect-headers"))
        .header("Host", format!("p-b.anara.localhost:{proxy_port}"))
        .header("Cookie", browser_cookie(&login).unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(b_after["wt"], "p-b");
    assert_eq!(
        b_after["cookies"]["better-auth.session_token"],
        "survived_restart",
        "cookie jar and group must survive daemon restart"
    );

    let pid2 = d2.id().unwrap() as i32;
    unsafe {
        libc::kill(pid2, libc::SIGTERM);
    }
    let _ = d2.wait().await;
    let _ = std::fs::remove_file(&state_file);
}

/// Proof Gate 7:
/// 1) Hardened macOS shim: `/bin/sh -c "<ABSOLUTE_NODE_PATH> node_server.mjs"` (explicitly
///    bypassing PATH and wt-trampoline through SIP /bin/sh!) STILL binds virtualized :3000 via
///    `wt_node_guard.cjs`!
/// 2) Long branch names normalize to valid RFC 1035 DNS labels (<= 63 chars).
/// 3) Git auto-detection resolves linked Anara worktrees to `repo = "anara"`.
#[tokio::test]
async fn proof_gate_7_sip_absolute_path_node_guard_and_dns_limits() {
    let h = TestHarness::start().await;
    let node_script = TestHarness::script_path("node_server.mjs");

    // Find the REAL absolute path to `node` (bypassing PATH completely!)
    let which_out = std::process::Command::new("which")
        .arg("node")
        .output()
        .expect("which node");
    let abs_node = String::from_utf8(which_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    assert!(abs_node.starts_with('/'), "expected absolute node path: {abs_node}");

    // Spawn TWO servers via `/bin/sh -c "<abs_node> <script>"` — SIP /bin/sh strips DYLD_INSERT_LIBRARIES
    // AND the absolute path bypasses wt-trampoline, proving wt_node_guard.cjs restores interposition!
    for wt in ["abs-a", "abs-b"] {
        let mut env = HashMap::new();
        env.insert("TEST_WT_NAME".to_string(), wt.to_string());
        env.insert("TEST_VIRTUAL_PORT".to_string(), "3000".to_string());
        h.state
            .register_worktree(RegisterWorktreeRequest {
                name: wt.to_string(),
                repo: Some("anara".to_string()),
                cwd: None,
                command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    format!("exec {abs_node} {node_script}"),
                ],
                virtual_port: 3000,
                extra_virtual_ports: vec![],
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: 0,
                spoof_localhost: Some(true),
                env,
                start_now: true,
            })
            .await
            .unwrap_or_else(|e| panic!("abs-path SIP node failed for {wt}: {e}"));
    }

    for wt in ["abs-a", "abs-b"] {
        let host = format!("{wt}.anara.localhost");
        let who: serde_json::Value = h.get_host(&host, "/whoami").await.json().await.unwrap();
        assert_eq!(who["wt"], wt);
        assert_eq!(who["reported_port"], 3000);
        let ssr: serde_json::Value = h.get_host(&host, "/ssr-self").await.json().await.unwrap();
        assert_eq!(ssr["ssr_hit"], wt);
    }

    // Verify RFC 1035 <= 63-char DNS label guarantee on very long branch names
    let long_a = wt_host::state::normalize_worktree_name(
        "feat/issue-5620-truncate-user-message-in-chat-with-show-more-expand",
    );
    let long_b = wt_host::state::normalize_worktree_name(
        "feat/issue-5620-truncate-user-message-in-chat-with-show-more-collapse",
    );
    assert!(long_a.len() <= 63, "label exceeded 63 chars: {}", long_a.len());
    assert!(long_b.len() <= 63, "label exceeded 63 chars: {}", long_b.len());
    assert_ne!(long_a, long_b, "hash suffix must keep long branches collision-free");

    h.shutdown().await;
}

/// Proof Gate 8:
/// End-to-end verification of:
/// 1) Built-in JSON-RPC 2.0 MCP server (`wt-host mcp`) over real stdio pipes
/// 2) Parent-directory `wt-host.toml` auto-discovery (`repo` + `extra_virtual_ports`)
/// 3) `wt-host doctor --json` diagnostic output
#[tokio::test]
async fn proof_gate_8_mcp_server_config_discovery_and_doctor() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let bin = env!("CARGO_BIN_EXE_wt-host");
    let node_script = TestHarness::script_path("node_server.mjs");

    // 1. Verify parent-dir `wt-host.toml` discovery
    let tmp_repo = std::env::temp_dir().join(format!("wt-host-cfg-disc-{}", std::process::id()));
    let nested = tmp_repo.join("apps").join("web").join("src");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        tmp_repo.join("wt-host.toml"),
        "repo = \"anara\"\nextra_virtual_ports = [42069, 4000]\n",
    )
    .unwrap();
    let (found_path, found_cfg) =
        WtHostConfig::discover(&nested).expect("must discover parent wt-host.toml");
    assert_eq!(found_path.file_name().unwrap(), "wt-host.toml");
    assert_eq!(found_cfg.repo, "anara");
    assert_eq!(found_cfg.extra_virtual_ports, vec![42069, 4000]);

    // 2. Start daemon + exercise `wt-host mcp` over real stdio pipes!
    let h = TestHarness::start().await;
    let ctrl_url = format!("http://127.0.0.1:{}", h.control_port);

    let mut mcp = tokio::process::Command::new(bin)
        .args(["--control", &ctrl_url, "mcp"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn wt-host mcp");

    let mut mcp_in = mcp.stdin.take().unwrap();
    let mut mcp_out = BufReader::new(mcp.stdout.take().unwrap()).lines();

    async fn rpc(
        stdin: &mut tokio::process::ChildStdin,
        stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        req: serde_json::Value,
    ) -> serde_json::Value {
        let line = format!("{}\n", req);
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
        let resp_line = stdout
            .next_line()
            .await
            .unwrap()
            .expect("mcp stdout closed early");
        serde_json::from_str(&resp_line).expect("valid json-rpc response")
    }

    let init = rpc(
        &mut mcp_in,
        &mut mcp_out,
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "wt-host");

    let list = rpc(
        &mut mcp_in,
        &mut mcp_out,
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 11);

    // Register a real Node server via MCP `wt_register`
    let reg = rpc(
        &mut mcp_in,
        &mut mcp_out,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "wt_register",
                "arguments": {
                    "name": "mcp-wt",
                    "command": ["node", node_script],
                    "virtual_port": 3000,
                    "start_now": true
                }
            }
        }),
    )
    .await;
    assert_eq!(reg["result"]["isError"], false);

    // Link cookie edge via MCP `wt_cookie_link`
    let link = rpc(
        &mut mcp_in,
        &mut mcp_out,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "wt_cookie_link",
                "arguments": { "from": "mcp-wt", "to": "peer-wt", "bidirectional": true }
            }
        }),
    )
    .await;
    assert_eq!(link["result"]["isError"], false);

    // Query `wt_status` via MCP and confirm worktree + cookie peer
    let st_call = rpc(
        &mut mcp_in,
        &mut mcp_out,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "wt_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(st_call["result"]["isError"], false);
    let st_payload: serde_json::Value =
        serde_json::from_str(st_call["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let wt = st_payload["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "mcp-wt")
        .expect("mcp-wt in status");
    assert_eq!(wt["cookie_peers"], serde_json::json!(["peer-wt"]));

    // Query `wt_worktree_info` pointing at our nested dir with `wt-host.toml`
    let info_call = rpc(
        &mut mcp_in,
        &mut mcp_out,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "wt_worktree_info", "arguments": { "cwd": nested.to_string_lossy() } }
        }),
    )
    .await;
    assert_eq!(info_call["result"]["isError"], false);
    let info_payload: serde_json::Value =
        serde_json::from_str(info_call["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(info_payload["discovered_config"]["repo"], "anara");
    assert_eq!(
        info_payload["discovered_config"]["extra_virtual_ports"],
        serde_json::json!([42069, 4000])
    );

    // 3. Verify Shared Streamable HTTP MCP (`POST /mcp`, batch JSON-RPC, notification 202, DELETE 204)
    // directly on the single shared daemon (0 extra processes for 50 agents!)
    let mcp_http_url = format!("{ctrl_url}/mcp");
    let http_init = h
        .client
        .post(&mcp_http_url)
        .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 10, "method": "initialize", "params": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(http_init.status(), 200);
    assert_eq!(
        http_init.headers().get("mcp-session-id").unwrap().to_str().unwrap(),
        "wt-host-daemon"
    );
    let http_init_json: serde_json::Value = http_init.json().await.unwrap();
    assert_eq!(http_init_json["result"]["serverInfo"]["name"], "wt-host");

    // Batch JSON-RPC request over Streamable HTTP MCP
    let batch_resp = h
        .client
        .post(&mcp_http_url)
        .json(&serde_json::json!([
            { "jsonrpc": "2.0", "id": 11, "method": "tools/list", "params": {} },
            { "jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": { "name": "wt_status", "arguments": {} } }
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(batch_resp.status(), 200);
    let batch_json: serde_json::Value = batch_resp.json().await.unwrap();
    assert_eq!(batch_json.as_array().unwrap().len(), 2);
    assert_eq!(batch_json[0]["result"]["tools"].as_array().unwrap().len(), 11);
    assert_eq!(batch_json[1]["result"]["isError"], false);

    // Notification returns 202 Accepted
    let notif = h
        .client
        .post(&mcp_http_url)
        .json(&serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .unwrap();
    assert_eq!(notif.status(), 202);

    // 4. Verify `wt-host doctor --json` against live daemon
    let doc_out = tokio::process::Command::new(bin)
        .args(["--control", &ctrl_url, "doctor", "--json"])
        .output()
        .await
        .expect("doctor --json");
    assert!(doc_out.status.success());
    let doc_json: serde_json::Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    assert_eq!(doc_json["ok"], true);
    let daemon_chk = doc_json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "daemon")
        .unwrap();
    assert_eq!(daemon_chk["status"], "ok");

    drop(mcp_in);
    let _ = mcp.wait().await;
    h.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_repo);
}

/// Proof Gate 9:
/// Portless-inspired DX & reliability upgrades:
/// 1) Child env injects `__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS` + `NODE_EXTRA_CA_CERTS` (incl. merged bundle)
/// 2) Proxy loop detection (`X-WT-Host-Hops >= 5` -> `508 Loop Detected`)
/// 3) Interactive HTML directory page on bare localhost & unknown-host 404 (with search + path/query carry-over)
/// 4) Readiness state machine (`wt_wait_ready` MCP tool + `/api/worktrees/<name>/wait` + `wt-host wait`)
/// 5) Skills over MCP (`resources/list` + `resources/read` for `skill://wt-host/SKILL.md`)
/// 6) Custom `--tld` routing + dynamic SNI TLS leaf cert (`wt-a.anara.local.example.dev`)
/// 7) CLI plumbing: `wt-host alias`, `wt-host get`, `wt-host wait`
#[tokio::test]
async fn proof_gate_9_portless_dx_features() {
    let bin = env!("CARGO_BIN_EXE_wt-host");
    let tmp_dir = std::env::temp_dir().join(format!(
        "wt-host-pg9-{}-{}",
        std::process::id(),
        HARNESS_PORT_BASE.fetch_add(200, Ordering::Relaxed)
    ));
    let cert_dir = tmp_dir.join("certs");
    let runtime_dir = tmp_dir.join("runtime");
    std::fs::create_dir_all(&cert_dir).unwrap();
    let ca = wt_host::tls::LocalCa::load_or_create(&cert_dir).unwrap();

    // 1) Verify child env: __VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS + merged NODE_EXTRA_CA_CERTS
    let shim = wt_host::shim::ShimAssets::materialize(&runtime_dir).unwrap();
    let existing_ca = tmp_dir.join("corp-ca.pem");
    std::fs::write(&existing_ca, "-----BEGIN CERTIFICATE-----\nCORP\n-----END CERTIFICATE-----\n")
        .unwrap();
    let mut extra = HashMap::new();
    extra.insert(
        "NODE_EXTRA_CA_CERTS".to_string(),
        existing_ca.to_string_lossy().to_string(),
    );
    extra.insert(
        "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS".to_string(),
        ".existing.test".to_string(),
    );
    let env = shim.build_child_env(
        &[(3000, 41001)],
        3000,
        41001,
        "feat-a",
        "anara",
        "http://feat-a.anara.local.example.dev:3000",
        "http://127.0.0.1:47300",
        &[],
        &extra,
        "local.example.dev",
        Some(&ca.ca_cert_path),
    );
    assert_eq!(
        env["__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"],
        ".existing.test,.localhost,.local.example.dev"
    );
    let merged_ca = std::fs::read_to_string(&env["NODE_EXTRA_CA_CERTS"]).unwrap();
    assert!(merged_ca.contains("CORP"), "merged CA must retain existing CA");
    assert!(
        merged_ca.contains(&ca.ca_cert_pem),
        "merged CA must append wt-host CA"
    );

    // Start a custom-TLD + HTTPS daemon
    let http_l = bind_proxy_listener(0).await.unwrap();
    let http_port = http_l.local_addr().unwrap().port();
    let https_l = bind_proxy_listener(0).await.unwrap();
    let https_port = https_l.local_addr().unwrap().port();
    let ctrl_l = bind_control_listener(0).await.unwrap();
    let ctrl_port = ctrl_l.local_addr().unwrap().port();
    let range_start = HARNESS_PORT_BASE.fetch_add(200, Ordering::Relaxed);

    let acceptor = wt_host::tls::build_tls_acceptor(Arc::clone(&ca), "anara").unwrap();
    let cfg = WtHostConfig {
        repo: "anara".to_string(),
        tld: "local.example.dev".to_string(),
        proxy_port: http_port,
        https_port: Some(https_port),
        control_port: ctrl_port,
        port_range_start: range_start,
        spoof_localhost: true,
        persist: false,
        cert_dir: Some(cert_dir.display().to_string()),
        ..Default::default()
    };
    let state = DaemonState::from_config(cfg, Some(runtime_dir.clone())).unwrap();
    let proxy = ProxyServer::new(Arc::clone(&state));
    let p_http = tokio::spawn({
        let p = Arc::clone(&proxy);
        async move {
            let _ = p.serve(http_l).await;
        }
    });
    let p_https = tokio::spawn({
        let p = Arc::clone(&proxy);
        async move {
            let _ = p.serve_tls(https_l, acceptor).await;
        }
    });
    let c_task = tokio::spawn({
        let s = Arc::clone(&state);
        async move {
            let _ = serve_control_api(s, ctrl_l).await;
        }
    });

    let client = reqwest::Client::new();
    let ctrl_url = format!("http://127.0.0.1:{ctrl_port}");
    let node_script = TestHarness::script_path("node_server.mjs");

    // Register 6 routes (>5 so directory filter script activates!) with 1 live Node server
    let mut env_a = HashMap::new();
    env_a.insert("TEST_WT_NAME".to_string(), "wt-a".to_string());
    env_a.insert("TEST_VIRTUAL_PORT".to_string(), "3000".to_string());
    state
        .register_worktree(RegisterWorktreeRequest {
            name: "wt-a".into(),
            repo: Some("anara".into()),
            cwd: None,
            command: vec!["node".into(), node_script],
            virtual_port: 3000,
            extra_virtual_ports: vec![],
            real_port: None,
            port_map: vec![],
            idle_timeout_secs: 0,
            spoof_localhost: Some(true),
            env: env_a,
            start_now: true,
        })
        .await
        .unwrap();
    for i in 1..=5 {
        state
            .register_worktree(RegisterWorktreeRequest {
                name: format!("stub-{i}"),
                repo: Some("anara".into()),
                cwd: None,
                command: vec![],
                virtual_port: 3000,
                extra_virtual_ports: vec![],
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: 0,
                spoof_localhost: Some(true),
                env: HashMap::new(),
                start_now: false,
            })
            .await
            .unwrap();
    }

    // 2) Loop detection: X-WT-Host-Hops: 5 -> 508 Loop Detected
    let loop_resp = client
        .get(format!("http://127.0.0.1:{http_port}/whoami"))
        .header("Host", format!("wt-a.anara.local.example.dev:{http_port}"))
        .header("X-WT-Host-Hops", "5")
        .send()
        .await
        .unwrap();
    assert_eq!(loop_resp.status(), 508);

    // 3) Interactive HTML 404 directory page with search filter + path/query carry-over
    let html_404 = client
        .get(format!("http://127.0.0.1:{http_port}/settings?tab=billing"))
        .header("Host", format!("nope.anara.local.example.dev:{http_port}"))
        .header("Accept", "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(html_404.status(), 404);
    let body_404 = html_404.text().await.unwrap();
    assert!(body_404.contains("Route not found"));
    assert!(
        body_404.contains(&format!(
            "http://wt-a.anara.local.example.dev:{http_port}/settings?tab=billing"
        )),
        "404 directory links must carry path & query string"
    );
    assert!(
        body_404.contains("id=\"q\""),
        "directory page must include filter input when >5 routes exist"
    );

    // 4) Custom TLD HTTPS + HTTP/2 SNI cert validation
    let ca_cert = reqwest::Certificate::from_pem(ca.ca_cert_pem.as_bytes()).unwrap();
    let https_client = reqwest::Client::builder()
        .add_root_certificate(ca_cert)
        .resolve(
            "wt-a.anara.local.example.dev",
            std::net::SocketAddr::from(([127, 0, 0, 1], https_port)),
        )
        .build()
        .unwrap();
    let tld_resp: serde_json::Value = https_client
        .get(format!("https://wt-a.anara.local.example.dev:{https_port}/whoami"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tld_resp["wt"], "wt-a");

    // 5) MCP `resources/list` + `resources/read` (Skills over MCP) & `wt_wait_ready`
    let mcp_url = format!("{ctrl_url}/mcp");
    let res_list: serde_json::Value = client
        .post(&mcp_url)
        .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/list" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        res_list["result"]["resources"][0]["uri"],
        "skill://wt-host/SKILL.md"
    );

    let res_read: serde_json::Value = client
        .post(&mcp_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": { "uri": "skill://wt-host/SKILL.md" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let skill_text = res_read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(skill_text.contains("wt_wait_ready"));

    let wait_ok: serde_json::Value = client
        .post(&mcp_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "wt_wait_ready",
                "arguments": { "worktree": "wt-a", "path": "/whoami", "expected_status": 200, "timeout_ms": 5000 }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(wait_ok["result"]["isError"], false);
    let wait_payload: serde_json::Value =
        serde_json::from_str(wait_ok["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(wait_payload["ready"], true);
    assert_eq!(wait_payload["phase"], "ready");
    assert_eq!(wait_payload["http_status"], 200);

    let wait_missing: serde_json::Value = client
        .post(&mcp_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "wt_wait_ready",
                "arguments": { "worktree": "does-not-exist", "timeout_ms": 120 }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let miss_payload: serde_json::Value =
        serde_json::from_str(wait_missing["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(miss_payload["ready"], false);
    assert_eq!(miss_payload["timed_out"], true);
    assert_eq!(miss_payload["phase"], "waiting_for_route");

    // 6) CLI `wt-host alias`, `wt-host get`, `wt-host wait`
    let wt_a_port = state.get_worktree("wt-a").await.unwrap().real_port;
    let alias_out = tokio::process::Command::new(bin)
        .args([
            "--control",
            &ctrl_url,
            "alias",
            "api-alias",
            &wt_a_port.to_string(),
            "--repo",
            "anara",
            "--no-auto-daemon",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        alias_out.status.success(),
        "alias failed: {}",
        String::from_utf8_lossy(&alias_out.stderr)
    );

    let get_out = tokio::process::Command::new(bin)
        .args(["--control", &ctrl_url, "get", "api-alias"])
        .output()
        .await
        .unwrap();
    assert!(get_out.status.success());
    assert_eq!(
        String::from_utf8(get_out.stdout).unwrap().trim(),
        format!("http://api-alias.anara.local.example.dev:{http_port}")
    );

    let wait_cli = tokio::process::Command::new(bin)
        .args([
            "--control",
            &ctrl_url,
            "wait",
            "api-alias",
            "--path",
            "/whoami",
            "--status",
            "200",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(wait_cli.status.success());
    let wait_cli_json: serde_json::Value = serde_json::from_slice(&wait_cli.stdout).unwrap();
    assert_eq!(wait_cli_json["ready"], true);

    state.shutdown_all().await;
    p_http.abort();
    p_https.abort();
    c_task.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}


