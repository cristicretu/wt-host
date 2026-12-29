use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

async fn spawn_fast_backend(wt: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let body_bytes = Bytes::from(format!("{{\"wt\":\"{wt}\",\"ok\":true}}"));
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let b = body_bytes.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let b = b.clone();
                    async move {
                        let path = req.uri().path();
                        if path == "/set-auth" {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(
                                        "set-cookie",
                                        "better-auth.session_token=live_sess_v1; Path=/; HttpOnly",
                                    )
                                    .header(
                                        "set-cookie",
                                        "__Host-session=host_sess_v1; Path=/; HttpOnly; Secure",
                                    )
                                    .header(
                                        "set-cookie",
                                        "better-auth.session_data=payload_abc123; Path=/",
                                    )
                                    .body(Full::new(b))
                                    .unwrap(),
                            );
                        }
                        if path == "/verify" {
                            let c = req
                                .headers()
                                .get("cookie")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            let h = req
                                .headers()
                                .get("host")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            let ok = h == "localhost:3000"
                                && c.contains("better-auth.session_token=live_sess_v1")
                                && c.contains("__Host-session=host_sess_v1")
                                && c.contains("theme=dark");
                            return Ok(Response::builder()
                                .status(if ok { StatusCode::OK } else { StatusCode::BAD_REQUEST })
                                .body(Full::new(Bytes::from(format!("{{\"ok\":{ok}}}"))))
                                .unwrap());
                        }
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Full::new(b))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .keep_alive(true)
                    .pipeline_flush(true)
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });
    (port, handle)
}

async fn post_json(client: &Client<HttpConnector, Full<Bytes>>, url: &str, body: serde_json::Value) {
    let req = Request::builder()
        .method("POST")
        .uri(url)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert!(resp.status().is_success(), "POST {url} failed: {}", resp.status());
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

#[tokio::main]
async fn main() {
    let bin = std::env::var("WT_HOST_BIN").expect("set WT_HOST_BIN");
    let proxy_port = free_port();
    let ctrl_port = free_port();
    let ctrl_base = format!("http://127.0.0.1:{ctrl_port}");

    let mut daemon = tokio::process::Command::new(&bin)
        .args([
            "daemon",
            "--repo",
            "anara",
            "--port",
            &proxy_port.to_string(),
            "--control-port",
            &ctrl_port.to_string(),
            "--port-range-start",
            "49200",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    let mut conn = HttpConnector::new();
    conn.set_nodelay(true);
    let client: Client<HttpConnector, Full<Bytes>> = Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(128)
        .build(conn);

    // Wait for daemon health
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if client
            .request(
                Request::builder()
                    .uri(format!("{ctrl_base}/api/health"))
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            break;
        }
        assert!(Instant::now() < deadline, "daemon health timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Register 50 worktrees; last 4 backed by ultra-fast Rust HTTP/1.1 servers
    let names = ["wt-46", "wt-47", "wt-48", "wt-49"];
    for i in 0..46 {
        post_json(
            &client,
            &format!("{ctrl_base}/api/worktrees"),
            serde_json::json!({
                "name": format!("wt-{i:02}"),
                "repo": "anara",
                "virtual_port": 3000
            }),
        )
        .await;
    }

    let mut live_ports = Vec::new();
    let mut handles = Vec::new();
    for &name in &names {
        let (port, h) = spawn_fast_backend(name).await;
        handles.push(h);
        live_ports.push((name, port));
        post_json(
            &client,
            &format!("{ctrl_base}/api/worktrees"),
            serde_json::json!({
                "name": name,
                "repo": "anara",
                "virtual_port": 3000,
                "real_port": port
            }),
        )
        .await;
    }

    post_json(
        &client,
        &format!("{ctrl_base}/api/cookies/group"),
        serde_json::json!({ "name": "ring", "members": names }),
    )
    .await;

    let browser_cookie = "ph_phc_abc123=1; _ga=GA1.1.987654321; _ga_XYZ=GS1.1; __stripe_mid=1111; __stripe_sid=aaaa; theme=dark; sidebar_collapsed=false; locale=en-US; better-auth.session_token=stale_old; __Host-anara_dt=dev999";

    // Seed cookies on wt-46 (propagates to wt-47..49) & drain dirty Set-Cookie + verify parity
    let seed_req = Request::builder()
        .uri(format!("http://127.0.0.1:{proxy_port}/set-auth"))
        .header("host", format!("wt-46.anara.localhost:{proxy_port}"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(client.request(seed_req).await.unwrap().status(), 200);

    for &name in &names {
        let host = format!("{name}.anara.localhost:{proxy_port}");
        let vreq = Request::builder()
            .uri(format!("http://127.0.0.1:{proxy_port}/verify"))
            .header("host", &host)
            .header("cookie", browser_cookie)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let vresp = client.request(vreq).await.unwrap();
        assert_eq!(vresp.status(), 200, "parity verify failed on {name}");
        let _ = vresp.into_body().collect().await.unwrap();
    }

    // Measure 32-worker pure-Rust concurrent throughput through external wt-host binary
    let workers = 32usize;
    let per_worker = 2_000usize;
    let total = workers * per_worker;

    // Warmup
    for &name in &names {
        let host = format!("{name}.anara.localhost:{proxy_port}");
        for _ in 0..50 {
            let r = Request::builder()
                .uri(format!("http://127.0.0.1:{proxy_port}/whoami"))
                .header("host", &host)
                .header("cookie", browser_cookie)
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = client.request(r).await.unwrap();
            let _ = resp.into_body().collect().await.unwrap();
        }
    }

    let t0 = Instant::now();
    let mut futs = Vec::new();
    for w in 0..workers {
        let c = client.clone();
        let (wt_name, _) = live_ports[w % live_ports.len()];
        let uri: http::Uri = format!("http://127.0.0.1:{proxy_port}/whoami").parse().unwrap();
        let host_hdr = format!("{wt_name}.anara.localhost:{proxy_port}");
        let orig_hdr = format!("http://{host_hdr}");
        let ref_hdr = format!("{orig_hdr}/workspace/doc-{w}");
        futs.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(per_worker);
            for _ in 0..per_worker {
                let s = Instant::now();
                let req = Request::builder()
                    .uri(uri.clone())
                    .header("host", &host_hdr)
                    .header("origin", &orig_hdr)
                    .header("referer", &ref_hdr)
                    .header("cookie", browser_cookie)
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let resp = c.request(req).await.unwrap();
                assert_eq!(resp.status(), 200);
                let _ = resp.into_body().collect().await.unwrap();
                lats.push(s.elapsed().as_secs_f64() * 1000.0);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(total);
    for f in futs {
        all_lats.extend(f.await.unwrap());
    }
    let elapsed = t0.elapsed().as_secs_f64();
    all_lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = all_lats[all_lats.len() / 2];
    let p95 = all_lats[(all_lats.len() * 95) / 100];
    let p99 = all_lats[(all_lats.len() * 99) / 100];
    let rps = total as f64 / elapsed;

    println!(
        "{{\"ok\":true,\"bin\":\"{}\",\"total_reqs\":{},\"workers\":{},\"rps\":{:.1},\"p50_ms\":{:.4},\"p95_ms\":{:.4},\"p99_ms\":{:.4}}}",
        bin, total, workers, rps, p50, p95, p99
    );

    let _ = daemon.kill().await;
    let _ = daemon.wait().await;
    for h in handles {
        h.abort();
    }
}
