use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use wt_host::config::WtHostConfig;
use wt_host::control::{bind_control_listener, serve_control_api};
use wt_host::git::detect_git_context;
use wt_host::mcp::run_mcp_stdio;
use wt_host::proxy::{bind_proxy_listener, ProxyServer};
use wt_host::setup::{run_doctor, run_init, run_setup, uninstall_launch_agent, SetupOptions};
use wt_host::shim::ShimAssets;
use wt_host::state::{
    default_runtime_dir, AutoStarted, DaemonState, ReadinessResult, RegisterWorktreeRequest, StatusResponse,
};
use wt_host::tls::{build_tls_acceptor, default_cert_dir, LocalCa};

#[derive(Parser)]
#[command(
    name = "wt-host",
    version,
    about = "Zero-port-collision dev server router, localhost:3000 virtualization, HTTPS/HTTP2 proxy, and cookie-sharing graph for git worktrees"
)]
struct Cli {
    /// Control API base URL for client subcommands
    #[arg(
        long,
        global = true,
        env = "WT_HOST_CONTROL_URL",
        default_value = "http://127.0.0.1:47300"
    )]
    control: String,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the wt-host reverse proxy & control daemon
    Daemon {
        /// Optional path to wt-host.toml
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Repo name used in <worktree>.<repo>.<tld>
        #[arg(long)]
        repo: Option<String>,
        /// Custom TLD/domain suffix (default: localhost; e.g. dev or local.company.dev for Apple Sign In)
        #[arg(long)]
        tld: Option<String>,
        /// Public HTTP proxy port (default 3000)
        #[arg(short, long)]
        port: Option<u16>,
        /// Enable local HTTPS + HTTP/2 on port 3443 (or set --https-port for custom port)
        #[arg(long)]
        tls: bool,
        /// Public HTTPS + HTTP/2 proxy port (implies --tls)
        #[arg(long)]
        https_port: Option<u16>,
        /// Directory for persistent local CA cert/key (default ~/.wt-host/certs)
        #[arg(long)]
        cert_dir: Option<PathBuf>,
        /// HTTP control API port on 127.0.0.1 (default 47300)
        #[arg(long)]
        control_port: Option<u16>,
        /// Starting port for internal worktree port allocations (default 41000)
        #[arg(long)]
        port_range_start: Option<u16>,
        /// Default worktree for bare localhost requests (when not an OAuth callback)
        #[arg(long)]
        default: Option<String>,
        /// Path to persisted state JSON (default ~/.wt-host/state.json)
        #[arg(long)]
        state_file: Option<PathBuf>,
        /// Disable loading/saving persisted state JSON
        #[arg(long)]
        no_persist: bool,
        /// Disable Host/Origin localhost spoofing by default
        #[arg(long)]
        no_spoof: bool,
        /// Set by `wt-host run`, which starts such a daemon again if it crashes
        #[arg(long, hide = true)]
        auto_started: bool,
    },

    /// Run a dev server command inside a virtualized localhost:3000 worktree (auto-detects git branch/repo & auto-starts daemon)
    Run {
        /// Worktree name (auto-detected from current git branch/worktree if omitted)
        #[arg(short, long)]
        worktree: Option<String>,
        /// Repo override (auto-detected from git common dir if omitted)
        #[arg(long)]
        repo: Option<String>,
        /// Primary virtual port the app thinks it binds (defaults to wt-host.toml or 3000)
        #[arg(long)]
        virtual_port: Option<u16>,
        /// Additional virtual ports to virtualize (merged with wt-host.toml extra_virtual_ports)
        #[arg(long = "map")]
        extra_virtual_ports: Vec<u16>,
        /// Disable Host/Origin localhost spoofing for this worktree
        #[arg(long)]
        no_spoof: bool,
        /// Do not auto-start the daemon if it is not running
        #[arg(long)]
        no_auto_daemon: bool,
        /// Enable HTTPS + HTTP/2 when auto-starting the daemon
        #[arg(long)]
        tls: bool,
        /// Command and arguments to execute (after `--`)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },

    /// Register a lazy wake-on-request managed worktree with the daemon
    Register {
        /// Worktree name (auto-detected from git if omitted)
        #[arg(short, long)]
        worktree: Option<String>,
        /// Optional repo override (auto-detected from git if omitted)
        #[arg(long)]
        repo: Option<String>,
        /// Working directory for the command
        #[arg(long)]
        cwd: Option<String>,
        /// Primary virtual port (defaults to wt-host.toml or 3000)
        #[arg(long)]
        virtual_port: Option<u16>,
        /// Additional virtual ports to virtualize (merged with wt-host.toml extra_virtual_ports)
        #[arg(long = "map")]
        extra_virtual_ports: Vec<u16>,
        /// Idle sleep timeout in seconds (0 = never auto-sleep)
        #[arg(long, default_value_t = 300)]
        idle_timeout: u64,
        /// Start immediately instead of waiting for first request
        #[arg(long)]
        start: bool,
        /// Disable localhost Host/Origin spoofing
        #[arg(long)]
        no_spoof: bool,
        /// Do not auto-start the daemon if it is not running
        #[arg(long)]
        no_auto_daemon: bool,
        /// Command to run when waking the worktree (after `--`)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },

    /// Unregister and stop a worktree
    Remove { worktree: String },

    /// Wake a sleeping managed worktree immediately
    Wake { worktree: String },

    /// Put a running managed worktree to sleep
    Sleep { worktree: String },

    /// Show recent stdout/stderr logs for a managed worktree
    Logs { worktree: String },

    /// Show live daemon status, routes, port maps, and cookie graph
    #[command(visible_alias = "ls")]
    Status {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Open a worktree's URL in the default browser (auto-detects current git worktree if omitted)
    Open {
        /// Worktree name (defaults to current git worktree)
        worktree: Option<String>,
        /// Open the HTTPS URL if TLS is enabled
        #[arg(long)]
        https: bool,
    },

    /// Print only a worktree's URL for shell scripts (auto-detects current git worktree if omitted)
    Get {
        /// Worktree name (defaults to current git worktree)
        worktree: Option<String>,
        /// Print the HTTPS URL if TLS is enabled
        #[arg(long)]
        https: bool,
    },

    /// Alias an already-running local server port (e.g. Docker Compose, Storybook) to a named URL
    Alias {
        /// Subdomain / route name (e.g. api, storybook, studio)
        name: String,
        /// Existing localhost port the service is already listening on
        port: u16,
        /// Optional repo override (auto-detected from git if omitted)
        #[arg(long)]
        repo: Option<String>,
        /// Disable localhost Host/Origin spoofing for this alias
        #[arg(long)]
        no_spoof: bool,
        /// Do not auto-start the daemon if it is not running
        #[arg(long)]
        no_auto_daemon: bool,
    },

    /// Wait until a worktree is registered, accepting TCP connections, and optionally returning a healthy HTTP status
    Wait {
        /// Worktree name (auto-detected from current git worktree if omitted)
        worktree: Option<String>,
        /// Optional HTTP path to probe (e.g. / or /api/health)
        #[arg(long)]
        path: Option<String>,
        /// Optional exact HTTP status code required (defaults to any status < 500 when --path is set)
        #[arg(long)]
        status: Option<u16>,
        /// Timeout in milliseconds (default 30000)
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u64,
        /// Do not automatically wake a sleeping managed worktree
        #[arg(long)]
        no_wake: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Manage the local HTTPS Root CA used for *.localhost + HTTP/2
    Tls {
        #[command(subcommand)]
        action: TlsCommands,
    },

    /// Generate a starter wt-host.toml at the repo root (auto-detects repo & framework ports)
    Init {
        /// Overwrite an existing wt-host.toml
        #[arg(long)]
        force: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// One-time machine setup: trust local HTTPS CA, install background service, install skills, and wire MCP
    Setup {
        /// Skip trusting the local HTTPS Root CA
        #[arg(long)]
        no_tls: bool,
        /// Skip installing the login background service (macOS LaunchAgent / Linux systemd)
        #[arg(long)]
        no_daemon: bool,
        /// Skip installing agent SKILL.md into ~/.agents/skills and ~/.claude/skills
        #[arg(long)]
        no_skills: bool,
        /// Skip auto-wiring MCP config for installed clients (Claude Code / Cursor)
        #[arg(long)]
        no_mcp: bool,
        /// HTTP proxy port for background service (default 3000)
        #[arg(long, default_value_t = 3000)]
        port: u16,
        /// HTTPS/HTTP2 proxy port for background service (default 3443)
        #[arg(long, default_value_t = 3443)]
        https_port: u16,
        /// Control API + shared MCP port for background service (default 47300)
        #[arg(long, default_value_t = 47300)]
        control_port: u16,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Diagnose shim, daemon, CA cert, LaunchAgent, skills, and workspace wt-host.toml
    Doctor {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Unload and remove the wt-host background LaunchAgent
    Uninstall {
        /// Also delete persisted ~/.wt-host/state.json
        #[arg(long)]
        purge: bool,
    },

    /// Run built-in JSON-RPC 2.0 MCP server over stdio for Claude Code, Codex, Cursor, and Diri
    Mcp,

    /// Inspect or modify the live cookie-sharing graph
    Cookie {
        #[command(subcommand)]
        action: CookieCommands,
    },
}

#[derive(Subcommand)]
enum TlsCommands {
    /// Print local CA certificate path and ensure CA files exist
    Status {
        #[arg(long)]
        cert_dir: Option<PathBuf>,
    },
    /// Trust the wt-host Local Dev CA in the user's login keychain (macOS, no sudo)
    Trust {
        #[arg(long)]
        cert_dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum CookieCommands {
    /// Show current cookie graph and jars
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Clear all groups and links (every worktree becomes isolated)
    Isolate,
    /// Set global default transitivity for link edges
    Mode {
        #[arg(long)]
        transitive: bool,
    },
    /// Create or update a symmetric cookie-sharing group
    Group {
        name: String,
        #[arg(required = true)]
        members: Vec<String>,
        /// Comma-separated glob patterns of cookie names to share
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Comma-separated glob patterns of cookie names to exclude
        #[arg(long, value_delimiter = ',')]
        exclude: Vec<String>,
    },
    /// Remove a cookie group
    Ungroup { name: String },
    /// Add a cookie-sharing link from <src> to <dst>
    Link {
        from: String,
        to: String,
        /// Make link bidirectional (from <-> to)
        #[arg(long)]
        both: bool,
        /// Propagate transitively across chained links
        #[arg(long, conflicts_with = "non_transitive")]
        transitive: bool,
        /// Restrict propagation to direct neighbors only
        #[arg(long, conflicts_with = "transitive")]
        non_transitive: bool,
        /// Comma-separated glob patterns of cookie names to share
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Comma-separated glob patterns of cookie names to exclude
        #[arg(long, value_delimiter = ',')]
        exclude: Vec<String>,
    },
    /// Remove a cookie-sharing link
    Unlink {
        from: String,
        to: String,
        /// Remove only the directed from -> to edge instead of both directions
        #[arg(long)]
        one_way: bool,
    },
    /// Clear all stored cookies in a worktree's jar
    Clear { worktree: String },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(cli).await {
        eprintln!("wt-host error: {err}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    let ctrl = cli.control.trim_end_matches('/').to_string();
    let command = match cli.command {
        Some(c) => c,
        None => {
            let cwd = std::env::current_dir().map_err(|e| format!("cannot read cwd: {e}"))?;
            let auto_cmd = detect_default_dev_command(&cwd).ok_or_else(|| {
                "no subcommand given and no `scripts.dev` found in package.json.\n\
                 Usage:\n  wt-host                    # auto-run package.json dev script\n  wt-host run -- pnpm dev    # run any command in current worktree\n  wt-host status             # inspect active routes"
                    .to_string()
            })?;
            Commands::Run {
                worktree: None,
                repo: None,
                virtual_port: None,
                extra_virtual_ports: Vec::new(),
                no_spoof: false,
                no_auto_daemon: false,
                tls: false,
                cmd: auto_cmd,
            }
        }
    };
    match command {
        Commands::Daemon {
            config,
            repo,
            tld,
            port,
            tls,
            https_port,
            cert_dir,
            control_port,
            port_range_start,
            default,
            state_file,
            no_persist,
            no_spoof,
            auto_started,
        } => {
            let mut cfg = match config {
                Some(p) => WtHostConfig::load(&p)?,
                None => {
                    let local = PathBuf::from("wt-host.toml");
                    if local.exists() {
                        WtHostConfig::load(&local)?
                    } else {
                        WtHostConfig::default()
                    }
                }
            };
            if let Some(r) = repo {
                cfg.repo = r;
            }
            if let Some(t) = tld {
                cfg.tld = wt_host::config::normalize_tld(&t);
            }
            if let Some(p) = port {
                cfg.proxy_port = p;
            }
            if let Some(hp) = https_port {
                cfg.https_port = Some(hp);
            } else if tls && cfg.https_port.is_none() {
                cfg.https_port = Some(3443);
            }
            if let Some(cd) = cert_dir {
                cfg.cert_dir = Some(cd.display().to_string());
            }
            if let Some(cp) = control_port {
                cfg.control_port = cp;
            }
            if let Some(prs) = port_range_start {
                cfg.port_range_start = prs;
            }
            if default.is_some() {
                cfg.default_worktree = default;
            }
            if no_persist {
                cfg.persist = false;
            }
            if let Some(sf) = state_file {
                cfg.state_file = Some(sf.display().to_string());
            }
            if no_spoof {
                cfg.spoof_localhost = false;
            }

            let cert_dir_path = cfg
                .cert_dir
                .as_ref()
                .map(PathBuf::from)
                .unwrap_or_else(default_cert_dir);
            let initial_worktrees = cfg.worktrees.clone();
            let control_port = cfg.control_port;
            let state = DaemonState::from_config(cfg, None)?;
            if auto_started {
                let _ = state.auto_started.set(AutoStarted {
                    args: std::env::args().skip(1).collect(),
                    cwd: std::env::current_dir().unwrap_or_default(),
                });
            }

            // Restore persisted cookie graph, jars, and managed worktrees before applying config overrides.
            if let Err(e) = state.restore_persisted_state().await {
                eprintln!("wt-host warning: failed to restore persisted state: {e}");
            }

            for (name, wt) in initial_worktrees {
                state
                    .register_worktree(RegisterWorktreeRequest {
                        name,
                        repo: None,
                        cwd: wt.cwd,
                        command: wt.command,
                        virtual_port: wt.virtual_port,
                        extra_virtual_ports: wt.extra_virtual_ports,
                        real_port: None,
                        port_map: vec![],
                        idle_timeout_secs: wt.idle_timeout_secs,
                        spoof_localhost: wt.spoof_localhost,
                        env: wt.env,
                        start_now: wt.auto_start,
                    })
                    .await?;
            }

            let proxy_v4 = bind_proxy_listener(state.proxy_port).await.map_err(|e| {
                format!("failed to bind proxy on 127.0.0.1:{}: {e}", state.proxy_port)
            })?;
            let proxy_v6 = TcpListener::bind(SocketAddr::from((
                [0, 0, 0, 0, 0, 0, 0, 1],
                state.proxy_port,
            )))
            .await
            .ok();

            let tls_bundle = if let Some(hp) = state.https_port {
                let ca = LocalCa::load_or_create(&cert_dir_path)?;
                let acceptor = build_tls_acceptor(Arc::clone(&ca), &state.repo)?;
                let tls_v4 = bind_proxy_listener(hp).await.map_err(|e| {
                    format!("failed to bind HTTPS proxy on 127.0.0.1:{hp}: {e}")
                })?;
                let tls_v6 =
                    TcpListener::bind(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], hp)))
                        .await
                        .ok();
                Some((hp, ca, acceptor, tls_v4, tls_v6))
            } else {
                None
            };

            let ctrl_listener = bind_control_listener(state.control_port)
                .await
                .map_err(|e| {
                    format!(
                        "failed to bind control API on 127.0.0.1:{}: {e}",
                        state.control_port
                    )
                })?;

            eprintln!(
                "wt-host daemon listening: http=http://*.{}.{}:{} control={} shim={}",
                state.repo,
                state.tld,
                state.proxy_port,
                state.control_url(),
                state.shim.shim_lib_path.display()
            );
            if let Some((hp, ref ca, _, _, _)) = tls_bundle {
                eprintln!(
                    "wt-host HTTPS/HTTP2 listening: https=https://*.{}.{}:{} ca={}",
                    state.repo,
                    state.tld,
                    hp,
                    ca.ca_cert_path.display()
                );
            }

            let reaper = state.spawn_idle_reaper();
            let proxy = ProxyServer::new(Arc::clone(&state));

            let p4 = Arc::clone(&proxy);
            tokio::spawn(async move {
                let _ = p4.serve(proxy_v4).await;
            });
            if let Some(v6) = proxy_v6 {
                let p6 = Arc::clone(&proxy);
                tokio::spawn(async move {
                    let _ = p6.serve(v6).await;
                });
            }
            if let Some((_, _, acceptor, tls_v4, tls_v6)) = tls_bundle {
                let pt4 = Arc::clone(&proxy);
                let acc4 = acceptor.clone();
                tokio::spawn(async move {
                    let _ = pt4.serve_tls(tls_v4, acc4).await;
                });
                if let Some(tv6) = tls_v6 {
                    let pt6 = Arc::clone(&proxy);
                    tokio::spawn(async move {
                        let _ = pt6.serve_tls(tv6, acceptor).await;
                    });
                }
            }
            let st_ctrl = Arc::clone(&state);
            tokio::spawn(async move {
                let _ = serve_control_api(st_ctrl, ctrl_listener).await;
            });

            wait_for_shutdown_signal().await;
            eprintln!("wt-host daemon shutting down...");
            // Tells the servers that still run that this is no crash
            let _ = std::fs::write(goodbye_path(control_port), &state.instance);
            reaper.abort();
            state.shutdown_all().await;
            Ok(())
        }

        Commands::Run {
            worktree,
            repo,
            virtual_port,
            extra_virtual_ports,
            no_spoof,
            no_auto_daemon,
            tls,
            cmd,
        } => {
            let cwd = std::env::current_dir().ok();
            let discovered_cfg = cwd.as_deref().and_then(WtHostConfig::discover);
            let detected = cwd.as_deref().and_then(detect_git_context);
            let resolved_wt = worktree
                .or_else(|| detected.as_ref().map(|d| d.worktree.clone()))
                .ok_or_else(|| {
                    "could not auto-detect git worktree; pass `--worktree <name>`".to_string()
                })?;
            let resolved_repo = repo
                .or_else(|| discovered_cfg.as_ref().map(|(_, c)| c.repo.clone()))
                .or_else(|| detected.as_ref().map(|d| d.repo.clone()));
            let resolved_vport = virtual_port
                .or_else(|| discovered_cfg.as_ref().map(|(_, c)| c.default_virtual_port))
                .unwrap_or(3000);
            let mut merged_extra = discovered_cfg
                .as_ref()
                .map(|(_, c)| c.extra_virtual_ports.clone())
                .unwrap_or_default();
            for p in extra_virtual_ports {
                if !merged_extra.contains(&p) {
                    merged_extra.push(p);
                }
            }
            let want_tls = tls
                || discovered_cfg
                    .as_ref()
                    .and_then(|(_, c)| c.https_port)
                    .is_some();

            if !no_auto_daemon {
                ensure_daemon_running(&ctrl, resolved_repo.as_deref(), want_tls).await?;
            }

            let body = RegisterWorktreeRequest {
                name: resolved_wt.clone(),
                repo: resolved_repo,
                cwd: cwd.map(|p| p.display().to_string()),
                command: vec![], // foreground runner owns the child process
                virtual_port: resolved_vport,
                extra_virtual_ports: merged_extra,
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: 0,
                spoof_localhost: if no_spoof { Some(false) } else { None },
                env: HashMap::new(),
                start_now: false,
            };

            let resp_val =
                http_request_json("POST", &format!("{ctrl}/api/worktrees"), Some(&body)).await?;
            let registered_name = resp_val["name"].as_str().unwrap_or(&resolved_wt).to_string();
            let public_url = resp_val["public_url"].as_str().unwrap_or("").to_string();
            let https_url = resp_val["https_url"].as_str().map(|s| s.to_string());
            let real_port = resp_val["real_port"].as_u64().unwrap_or(0) as u16;
            let reg_repo = resp_val["repo"].as_str().unwrap_or("app").to_string();
            let port_map: Vec<(u16, u16)> = resp_val["port_map"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|pair| {
                            let p = pair.as_array()?;
                            Some((p.first()?.as_u64()? as u16, p.get(1)?.as_u64()? as u16))
                        })
                        .collect()
                })
                .unwrap_or_else(|| vec![(resolved_vport, real_port)]);
            let cookie_peers: Vec<String> = resp_val["cookie_peers"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            let shim = ShimAssets::materialize(&default_runtime_dir())?;
            let host_str = resp_val["host"].as_str().unwrap_or("");
            let reg_tld = host_str
                .strip_prefix(&format!("{registered_name}.{reg_repo}."))
                .filter(|s| !s.is_empty())
                .unwrap_or("localhost");
            let ca_path = default_cert_dir().join("ca-cert.pem");
            let ca_opt = ca_path.is_file().then_some(ca_path.as_path());
            let child_env = shim.build_child_env(
                &port_map,
                resolved_vport,
                real_port,
                &registered_name,
                &reg_repo,
                &public_url,
                &ctrl,
                &cookie_peers,
                &HashMap::new(),
                reg_tld,
                ca_opt,
            );

            let https_suffix = https_url
                .as_deref()
                .map(|u| format!(" | {u}"))
                .unwrap_or_default();
            eprintln!(
                "wt-host: {} -> {}{} (virtual :{} -> real :{}, peers: {})",
                registered_name,
                public_url,
                https_suffix,
                resolved_vport,
                real_port,
                if cookie_peers.is_empty() {
                    "isolated".to_string()
                } else {
                    cookie_peers.join(",")
                }
            );

            let mut child = tokio::process::Command::new(&cmd[0])
                .args(&cmd[1..])
                .env_clear()
                .envs(child_env)
                .spawn()
                .map_err(|e| format!("failed to spawn `{}`: {e}", cmd.join(" ")))?;

            let running = RegisterWorktreeRequest {
                name: registered_name.clone(),
                port_map,
                ..body
            };
            let exit_code = tokio::select! {
                res = child.wait() => {
                    res.map(|s| s.code().unwrap_or(0)).unwrap_or(1)
                }
                _ = keep_registered(&ctrl, &running, real_port, !no_auto_daemon) => unreachable!(),
                signal = wait_for_shutdown_signal() => {
                    stop_process_tree(&mut child, signal).await;
                    128 + signal
                }
            };

            // The name may belong to a second run by now, started in the same worktree.
            let url = format!("{ctrl}/api/worktrees/{registered_name}");
            let owner = http_request_json::<serde_json::Value>("GET", &url, None).await;
            if !owner.is_ok_and(|w| w["real_port"] != real_port) {
                let _ = http_request_json::<serde_json::Value>("DELETE", &url, None).await;
            }

            if exit_code != 0 {
                std::process::exit(exit_code);
            }
            Ok(())
        }

        Commands::Register {
            worktree,
            repo,
            cwd,
            virtual_port,
            extra_virtual_ports,
            idle_timeout,
            start,
            no_spoof,
            no_auto_daemon,
            cmd,
        } => {
            let cwd_path = cwd
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| std::env::current_dir().ok());
            let discovered_cfg = cwd_path.as_deref().and_then(WtHostConfig::discover);
            let detected = cwd_path.as_deref().and_then(detect_git_context);
            let resolved_wt = worktree
                .or_else(|| detected.as_ref().map(|d| d.worktree.clone()))
                .ok_or_else(|| {
                    "could not auto-detect git worktree; pass `--worktree <name>`".to_string()
                })?;
            let resolved_repo = repo
                .or_else(|| discovered_cfg.as_ref().map(|(_, c)| c.repo.clone()))
                .or_else(|| detected.as_ref().map(|d| d.repo.clone()));
            let resolved_vport = virtual_port
                .or_else(|| discovered_cfg.as_ref().map(|(_, c)| c.default_virtual_port))
                .unwrap_or(3000);
            let mut merged_extra = discovered_cfg
                .as_ref()
                .map(|(_, c)| c.extra_virtual_ports.clone())
                .unwrap_or_default();
            for p in extra_virtual_ports {
                if !merged_extra.contains(&p) {
                    merged_extra.push(p);
                }
            }
            let want_tls = discovered_cfg
                .as_ref()
                .and_then(|(_, c)| c.https_port)
                .is_some();

            if !no_auto_daemon {
                ensure_daemon_running(&ctrl, resolved_repo.as_deref(), want_tls).await?;
            }

            let body = RegisterWorktreeRequest {
                name: resolved_wt,
                repo: resolved_repo,
                cwd: cwd_path.map(|p| p.display().to_string()),
                command: cmd,
                virtual_port: resolved_vport,
                extra_virtual_ports: merged_extra,
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: idle_timeout,
                spoof_localhost: if no_spoof { Some(false) } else { None },
                env: HashMap::new(),
                start_now: start,
            };
            let val =
                http_request_json("POST", &format!("{ctrl}/api/worktrees"), Some(&body)).await?;
            println!("{}", serde_json::to_string_pretty(&val).unwrap());
            Ok(())
        }

        Commands::Remove { worktree } => {
            let val = http_request_json::<serde_json::Value>(
                "DELETE",
                &format!("{ctrl}/api/worktrees/{worktree}"),
                None,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&val).unwrap());
            Ok(())
        }

        Commands::Wake { worktree } => {
            let val = http_request_json::<serde_json::Value>(
                "POST",
                &format!("{ctrl}/api/worktrees/{worktree}/wake"),
                None,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&val).unwrap());
            Ok(())
        }

        Commands::Sleep { worktree } => {
            let val = http_request_json::<serde_json::Value>(
                "POST",
                &format!("{ctrl}/api/worktrees/{worktree}/sleep"),
                None,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&val).unwrap());
            Ok(())
        }

        Commands::Logs { worktree } => {
            let val = http_request_json::<serde_json::Value>(
                "GET",
                &format!("{ctrl}/api/logs/{worktree}"),
                None,
            )
            .await?;
            if let Some(lines) = val["lines"].as_array() {
                for l in lines {
                    if let Some(s) = l.as_str() {
                        println!("{s}");
                    }
                }
            }
            Ok(())
        }

        Commands::Status { json } => {
            let val = http_request_json::<serde_json::Value>(
                "GET",
                &format!("{ctrl}/api/status"),
                None,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
            } else {
                let st: StatusResponse =
                    serde_json::from_value(val).map_err(|e| format!("parse error: {e}"))?;
                let https_info = st
                    .https_port
                    .map(|p| format!(", https: :{p}"))
                    .unwrap_or_default();
                println!(
                    "wt-host (repo: {}, http: :{}{} , control: {})",
                    st.repo, st.proxy_port, https_info, st.control_url
                );
                if st.worktrees.is_empty() {
                    println!("  no worktrees registered");
                } else {
                    for wt in &st.worktrees {
                        let peers = if wt.cookie_peers.is_empty() {
                            "isolated".to_string()
                        } else {
                            wt.cookie_peers.join(",")
                        };
                        println!(
                            "  {:<22} {:<10} {}  (:{} -> :{})  cookies=[{}]",
                            wt.name,
                            format!("{:?}", wt.status).to_lowercase(),
                            wt.public_url,
                            wt.virtual_port,
                            wt.real_port,
                            peers
                        );
                    }
                }
                println!(
                    "  metrics: reqs={} wakes={} sleeps={} oauth={} ws={}",
                    st.metrics.requests_total,
                    st.metrics.wakes_total,
                    st.metrics.sleeps_total,
                    st.metrics.oauth_callbacks_routed,
                    st.metrics.websocket_upgrades
                );
            }
            Ok(())
        }

        Commands::Open { worktree, https } => {
            let target_wt = worktree
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .as_deref()
                        .and_then(detect_git_context)
                        .map(|d| d.worktree)
                })
                .ok_or_else(|| "specify a worktree name or run inside a git repo".to_string())?;

            let val = http_request_json::<serde_json::Value>(
                "GET",
                &format!("{ctrl}/api/status"),
                None,
            )
            .await?;
            let st: StatusResponse =
                serde_json::from_value(val).map_err(|e| format!("parse error: {e}"))?;
            let norm = wt_host::state::normalize_worktree_name(&target_wt);
            let wt = st
                .worktrees
                .iter()
                .find(|w| w.name == norm)
                .ok_or_else(|| format!("worktree '{norm}' is not registered"))?;

            let url = if https {
                wt.https_url.as_deref().unwrap_or(&wt.public_url)
            } else {
                &wt.public_url
            };
            println!("{url}");
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let _ = std::process::Command::new(opener).arg(url).spawn();
            Ok(())
        }

        Commands::Get { worktree, https } => {
            let target_wt = worktree
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .as_deref()
                        .and_then(detect_git_context)
                        .map(|d| d.worktree)
                })
                .ok_or_else(|| "specify a worktree name or run inside a git repo".to_string())?;

            let val = http_request_json::<serde_json::Value>(
                "GET",
                &format!("{ctrl}/api/status"),
                None,
            )
            .await?;
            let st: StatusResponse =
                serde_json::from_value(val).map_err(|e| format!("parse error: {e}"))?;
            let norm = wt_host::state::normalize_worktree_name(&target_wt);
            let wt = st
                .worktrees
                .iter()
                .find(|w| w.name == norm)
                .ok_or_else(|| format!("worktree '{norm}' is not registered"))?;

            let url = if https {
                wt.https_url.as_deref().unwrap_or(&wt.public_url)
            } else {
                &wt.public_url
            };
            println!("{url}");
            Ok(())
        }

        Commands::Alias {
            name,
            port,
            repo,
            no_spoof,
            no_auto_daemon,
        } => {
            let cwd = std::env::current_dir().ok();
            let discovered_cfg = cwd.as_deref().and_then(WtHostConfig::discover);
            let detected = cwd.as_deref().and_then(detect_git_context);
            let resolved_repo = repo
                .or_else(|| discovered_cfg.as_ref().map(|(_, c)| c.repo.clone()))
                .or_else(|| detected.as_ref().map(|d| d.repo.clone()));
            let want_tls = discovered_cfg
                .as_ref()
                .and_then(|(_, c)| c.https_port)
                .is_some();

            if !no_auto_daemon {
                ensure_daemon_running(&ctrl, resolved_repo.as_deref(), want_tls).await?;
            }

            let body = RegisterWorktreeRequest {
                name,
                repo: resolved_repo,
                cwd: cwd.map(|p| p.display().to_string()),
                command: vec![],
                virtual_port: port,
                extra_virtual_ports: vec![],
                real_port: Some(port),
                port_map: vec![],
                idle_timeout_secs: 0,
                spoof_localhost: if no_spoof { Some(false) } else { None },
                env: HashMap::new(),
                start_now: false,
            };
            let val =
                http_request_json("POST", &format!("{ctrl}/api/worktrees"), Some(&body)).await?;
            let url = val["public_url"].as_str().unwrap_or("");
            if let Some(https_url) = val["https_url"].as_str() {
                println!("{url}  ({https_url}) -> 127.0.0.1:{port}");
            } else {
                println!("{url} -> 127.0.0.1:{port}");
            }
            Ok(())
        }

        Commands::Wait {
            worktree,
            path,
            status,
            timeout_ms,
            no_wake,
            json,
        } => {
            let target_wt = worktree
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .as_deref()
                        .and_then(detect_git_context)
                        .map(|d| d.worktree)
                })
                .ok_or_else(|| "specify a worktree name or run inside a git repo".to_string())?;
            let norm = wt_host::state::normalize_worktree_name(&target_wt);
            let body = serde_json::json!({
                "path": path,
                "expected_status": status,
                "timeout_ms": timeout_ms,
                "wake": !no_wake,
            });
            let val = http_request_json(
                "POST",
                &format!("{ctrl}/api/worktrees/{norm}/wait"),
                Some(&body),
            )
            .await?;
            let res: ReadinessResult =
                serde_json::from_value(val.clone()).map_err(|e| format!("parse error: {e}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
            } else if res.ready {
                println!(
                    "ready: {} ({}ms) — {}",
                    res.public_url.as_deref().unwrap_or(&res.worktree),
                    res.elapsed_ms,
                    res.detail
                );
            } else {
                eprintln!(
                    "not ready ({:?}, {}ms): {}",
                    res.phase, res.elapsed_ms, res.detail
                );
            }
            if !res.ready {
                std::process::exit(1);
            }
            Ok(())
        }

        Commands::Tls { action } => match action {
            TlsCommands::Status { cert_dir } => {
                let dir = cert_dir.unwrap_or_else(default_cert_dir);
                let ca = LocalCa::load_or_create(&dir)?;
                println!("CA cert: {}", ca.ca_cert_path.display());
                println!("CA key:  {}", ca.ca_key_path.display());
                if cfg!(target_os = "macos") {
                    println!(
                        "Trust (no sudo): wt-host tls trust\n  (runs: security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db {})",
                        ca.ca_cert_path.display()
                    );
                }
                Ok(())
            }
            TlsCommands::Trust { cert_dir } => {
                let dir = cert_dir.unwrap_or_else(default_cert_dir);
                let ca = LocalCa::load_or_create(&dir)?;
                if cfg!(target_os = "macos") {
                    let home = std::env::var("HOME").map_err(|_| "HOME not set".to_string())?;
                    let keychain = format!("{home}/Library/Keychains/login.keychain-db");
                    let status = std::process::Command::new("security")
                        .args([
                            "add-trusted-cert",
                            "-r",
                            "trustRoot",
                            "-k",
                            &keychain,
                            &ca.ca_cert_path.to_string_lossy(),
                        ])
                        .status()
                        .map_err(|e| format!("failed to run security tool: {e}"))?;
                    if !status.success() {
                        return Err(format!(
                            "security add-trusted-cert exited with {}",
                            status.code().unwrap_or(1)
                        ));
                    }
                    println!("Trusted {} in login keychain.", ca.ca_cert_path.display());
                    Ok(())
                } else {
                    println!(
                        "Install {} into your system CA store (e.g. update-ca-certificates).",
                        ca.ca_cert_path.display()
                    );
                    Ok(())
                }
            }
        },

        Commands::Init { force, json } => {
            let cwd = std::env::current_dir().map_err(|e| format!("cannot read cwd: {e}"))?;
            let report = run_init(&cwd, force)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!("Created {}", report.path);
                println!(
                    "  repo={} default_port={} extra_ports={:?} https_port={}",
                    report.repo,
                    report.default_virtual_port,
                    report.extra_virtual_ports,
                    report.https_port
                );
                println!("\nRun inside any worktree:\n  wt-host run -- pnpm dev");
            }
            Ok(())
        }

        Commands::Setup {
            no_tls,
            no_daemon,
            no_skills,
            no_mcp,
            port,
            https_port,
            control_port,
            json,
        } => {
            let report = run_setup(SetupOptions {
                trust_tls: !no_tls,
                install_daemon: !no_daemon,
                install_skills: !no_skills,
                wire_mcp: !no_mcp,
                proxy_port: port,
                https_port,
                control_port,
                cert_dir: None,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!("wt-host setup complete:");
                println!("  binary:  {}", report.binary);
                println!("  shim:    {}", report.shim_lib);
                println!(
                    "  CA:      {} (trusted={:?})",
                    report.ca_cert, report.tls_trusted
                );
                if let Some(ref svc) = report.service {
                    println!("  service: {svc}");
                }
                if !report.installed_skills.is_empty() {
                    println!("  skills:");
                    for s in &report.installed_skills {
                        println!("    - {s}");
                    }
                }
                if !report.configured_mcp_clients.is_empty() {
                    println!("  mcp auto-configured:");
                    for c in &report.configured_mcp_clients {
                        println!("    - {c}");
                    }
                }
                println!(
                    "\nShared 1-daemon MCP endpoint: {}\nConfig for any other MCP client:\n{}",
                    report.mcp_url,
                    serde_json::to_string_pretty(&report.mcp_config_snippet).unwrap()
                );
            }
            Ok(())
        }

        Commands::Doctor { json } => {
            let report = run_doctor(&ctrl).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                for c in &report.checks {
                    println!("[{:<4}] {:<18} {}", c.status, c.name, c.detail);
                }
            }
            if !report.ok {
                std::process::exit(1);
            }
            Ok(())
        }

        Commands::Uninstall { purge } => {
            let removed = uninstall_launch_agent(purge)?;
            if removed.is_empty() {
                println!("wt-host: nothing to uninstall");
            } else {
                for r in removed {
                    println!("removed {r}");
                }
            }
            Ok(())
        }

        Commands::Mcp => run_mcp_stdio(ctrl).await,

        Commands::Cookie { action } => match action {
            CookieCommands::Status { json: _ } => {
                let val = http_request_json::<serde_json::Value>(
                    "GET",
                    &format!("{ctrl}/api/cookies"),
                    None,
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
                Ok(())
            }
            CookieCommands::Isolate => {
                let val = http_request_json(
                    "POST",
                    &format!("{ctrl}/api/cookies/mode"),
                    Some(&serde_json::json!({ "isolated": true })),
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
                Ok(())
            }
            CookieCommands::Mode { transitive } => {
                let val = http_request_json(
                    "POST",
                    &format!("{ctrl}/api/cookies/mode"),
                    Some(&serde_json::json!({ "transitive": transitive })),
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
                Ok(())
            }
            CookieCommands::Group {
                name,
                members,
                only,
                exclude,
            } => {
                let val = http_request_json(
                    "POST",
                    &format!("{ctrl}/api/cookies/group"),
                    Some(&serde_json::json!({
                        "name": name,
                        "members": members,
                        "only": only,
                        "exclude": exclude
                    })),
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
                Ok(())
            }
            CookieCommands::Ungroup { name } => {
                let val = http_request_json::<serde_json::Value>(
                    "DELETE",
                    &format!("{ctrl}/api/cookies/group/{name}"),
                    None,
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
                Ok(())
            }
            CookieCommands::Link {
                from,
                to,
                both,
                transitive,
                non_transitive,
                only,
                exclude,
            } => {
                let trans_opt = if transitive {
                    Some(true)
                } else if non_transitive {
                    Some(false)
                } else {
                    None
                };
                let val = http_request_json(
                    "POST",
                    &format!("{ctrl}/api/cookies/link"),
                    Some(&serde_json::json!({
                        "from": from,
                        "to": to,
                        "bidirectional": both,
                        "transitive": trans_opt,
                        "only": only,
                        "exclude": exclude
                    })),
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
                Ok(())
            }
            CookieCommands::Unlink { from, to, one_way } => {
                let val = http_request_json(
                    "POST",
                    &format!("{ctrl}/api/cookies/unlink"),
                    Some(&serde_json::json!({
                        "from": from,
                        "to": to,
                        "bidirectional": !one_way
                    })),
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
                Ok(())
            }
            CookieCommands::Clear { worktree } => {
                let val = http_request_json::<serde_json::Value>(
                    "DELETE",
                    &format!("{ctrl}/api/cookies/jar/{worktree}"),
                    None,
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
                Ok(())
            }
        },
    }
}

/// Look after a running server: start the daemon again if it crashed, and register the server again
/// when the daemon that knew it was replaced (after a crash or an update), or when a second run took
/// over its name and has ended. Never returns.
///
/// A name that `wt-host remove` took away stays away, and so does a daemon that was stopped.
async fn keep_registered(
    ctrl: &str,
    running: &RegisterWorktreeRequest,
    real_port: u16,
    restart_daemon: bool,
) {
    let health_url = format!("{ctrl}/api/health");
    let worktree_url = format!("{ctrl}/api/worktrees/{}", running.name);
    let control_port = parse_port_from_url(ctrl).unwrap_or(47300);
    let instance_of = |health: &serde_json::Value| health["instance"].as_str().map(str::to_string);

    let mut last_health = http_request_json::<()>("GET", &health_url, None).await.ok();
    let mut known_instance = last_health.as_ref().and_then(instance_of);
    let mut taken_over = false;
    let mut healthy_since = Instant::now();
    let mut pause = Duration::ZERO; // between attempts, longer every time if it keeps crashing
    let mut next_attempt = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let health = match http_request_json::<()>("GET", &health_url, None).await {
            Ok(health) => health,
            Err(_) => {
                let started = last_health
                    .as_ref()
                    .and_then(|h| serde_json::from_value::<AutoStarted>(h["auto_started"].clone()).ok());
                let Some(started) = started.filter(|_| restart_daemon) else {
                    continue;
                };
                let gone = tokio::net::TcpStream::connect(("127.0.0.1", control_port)).await.is_err();
                let said_goodbye = std::fs::read_to_string(goodbye_path(control_port)).ok()
                    == last_health.as_ref().and_then(instance_of);
                if !gone || said_goodbye || Instant::now() < next_attempt {
                    continue;
                }
                if healthy_since.elapsed() > Duration::from_secs(60) {
                    pause = Duration::ZERO;
                }
                match start_daemon(ctrl, &started).await {
                    Ok(true) => eprintln!("wt-host: the daemon had crashed and is running again"),
                    Ok(false) => {} // another run was faster
                    Err(e) if pause.is_zero() => eprintln!("wt-host: the daemon crashed. {e}"),
                    Err(_) => {}
                }
                pause = (pause * 2).clamp(Duration::from_secs(2), Duration::from_secs(60));
                next_attempt = Instant::now() + pause;
                healthy_since = Instant::now();
                continue;
            }
        };
        let instance = instance_of(&health);
        last_health = Some(health);
        match http_request_json::<()>("GET", &worktree_url, None).await {
            Ok(current) => {
                taken_over = current["real_port"] != real_port;
                known_instance = instance;
            }
            Err(e) if e.starts_with("HTTP 404") => {
                if instance == known_instance && !taken_over {
                    continue;
                }
                let url = format!("{ctrl}/api/worktrees");
                if http_request_json("POST", &url, Some(running)).await.is_ok() {
                    taken_over = false;
                    known_instance = instance;
                }
            }
            Err(_) => {}
        }
    }
}

/// Where a daemon leaves its instance when it is stopped, as opposed to crashing.
fn goodbye_path(control_port: u16) -> PathBuf {
    default_runtime_dir().join(format!("stopped-{control_port}"))
}

/// If the daemon is not already responding at `ctrl`, start one in the background.
async fn ensure_daemon_running(ctrl: &str, repo: Option<&str>, tls: bool) -> Result<(), String> {
    if is_healthy(ctrl).await {
        return Ok(());
    }
    let control_port = parse_port_from_url(ctrl).unwrap_or(47300);
    let mut args: Vec<String> = ["daemon", "--auto-started", "--control-port"].map(Into::into).into();
    args.push(control_port.to_string());
    if let Some(r) = repo {
        args.extend(["--repo".into(), r.into()]);
    }
    if tls {
        args.push("--tls".into());
    }
    let how = AutoStarted {
        args,
        cwd: std::env::current_dir().unwrap_or_default(),
    };
    if start_daemon(ctrl, &how).await? {
        eprintln!("wt-host: auto-started daemon (log: {})", daemon_log_path().display());
    }
    Ok(())
}

async fn is_healthy(ctrl: &str) -> bool {
    http_request_json::<()>("GET", &format!("{ctrl}/api/health"), None)
        .await
        .is_ok()
}

fn daemon_log_path() -> PathBuf {
    let runtime = default_runtime_dir();
    runtime.parent().unwrap_or(&runtime).join("daemon.log")
}

/// Start a detached daemon and wait up to 4s until it answers. Returns false when somebody else
/// started it in the meantime: servers in several worktrees notice a crash at the same moment.
async fn start_daemon(ctrl: &str, how: &AutoStarted) -> Result<bool, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let control_port = parse_port_from_url(ctrl).unwrap_or(47300);
    let _ = std::fs::create_dir_all(default_runtime_dir());
    let lock = std::fs::File::create(default_runtime_dir().join(format!("starting-{control_port}")))
        .map_err(|e| format!("cannot write to {}: {e}", default_runtime_dir().display()))?;
    let waiting_since = Instant::now();
    // Held until this function returns, and given back by the system if we are killed
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if waiting_since.elapsed() > Duration::from_secs(6) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if is_healthy(ctrl).await {
        return Ok(false);
    }

    let exe = std::env::current_exe().map_err(|e| format!("cannot locate wt-host binary: {e}"))?;
    let log_path = daemon_log_path();
    let log = || {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_or_else(|_| Stdio::null(), Stdio::from)
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(&how.args).stdin(Stdio::null()).stdout(log()).stderr(log());
    if how.cwd.is_dir() {
        cmd.current_dir(&how.cwd);
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut daemon = cmd
        .spawn()
        .map_err(|e| format!("failed to auto-start wt-host daemon: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(4);
    while !is_healthy(ctrl).await {
        if Instant::now() >= deadline || matches!(daemon.try_wait(), Ok(Some(_))) {
            return Err(format!(
                "auto-started daemon did not become healthy at {ctrl}; inspect {}",
                log_path.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Nobody waits for it otherwise, and after a crash it would stay around as a zombie
    std::thread::spawn(move || daemon.wait());
    Ok(true)
}

fn parse_port_from_url(url: &str) -> Option<u16> {
    let rest = url.split("://").nth(1)?;
    let host_port = rest.split('/').next()?;
    let port_str = host_port.rsplit(':').next()?;
    port_str.parse().ok()
}

/// Detect the default dev command from `package.json` (`scripts.dev`) + lockfile package manager
/// so running bare `wt-host` starts the repo's dev server automatically.
fn detect_default_dev_command(cwd: &std::path::Path) -> Option<Vec<String>> {
    let pkg_path = cwd.join("package.json");
    let raw = std::fs::read_to_string(&pkg_path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let dev_script = parsed.get("scripts")?.get("dev")?.as_str()?;
    if dev_script.trim().is_empty() {
        return None;
    }

    // Walk up briefly to detect lockfile in monorepo root as well.
    let mut pm = "npm";
    let mut cur = cwd.to_path_buf();
    for _ in 0..5 {
        if cur.join("pnpm-lock.yaml").is_file() {
            pm = "pnpm";
            break;
        }
        if cur.join("bun.lock").is_file() || cur.join("bun.lockb").is_file() {
            pm = "bun";
            break;
        }
        if cur.join("yarn.lock").is_file() {
            pm = "yarn";
            break;
        }
        if cur.join("package-lock.json").is_file() {
            pm = "npm";
            break;
        }
        if !cur.pop() {
            break;
        }
    }

    Some(match pm {
        "pnpm" => vec!["pnpm".into(), "dev".into()],
        "bun" => vec!["bun".into(), "run".into(), "dev".into()],
        "yarn" => vec!["yarn".into(), "dev".into()],
        _ => vec!["npm".into(), "run".into(), "dev".into()],
    })
}

/// Returns the number of the signal that arrived. SIGHUP is a terminal being closed.
async fn wait_for_shutdown_signal() -> i32 {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).expect("sigterm handler");
    let mut sighup = signal(SignalKind::hangup()).expect("sighup handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => libc::SIGINT,
        _ = sigterm.recv() => libc::SIGTERM,
        _ = sighup.recv() => libc::SIGHUP,
    }
}

/// Every process started by `root`, directly or not. `npm run dev` is three deep: npm, sh, node.
fn descendants(root: i32) -> Vec<i32> {
    let Ok(ps) = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid="])
        .output()
    else {
        return vec![];
    };
    let table = String::from_utf8_lossy(&ps.stdout);
    let pairs: Vec<(i32, i32)> = table
        .lines()
        .filter_map(|line| {
            let mut columns = line.split_whitespace().map(str::parse);
            Some((columns.next()?.ok()?, columns.next()?.ok()?))
        })
        .collect();
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        found.extend(pairs.iter().filter(|(_, pp)| *pp == parent).map(|(p, _)| *p));
        next += 1;
    }
    found.split_off(1)
}

/// Stop a dev server with everything it started. Killing only the first process leaves the actual
/// server running when it was started through `npm` or a shell.
async fn stop_process_tree(child: &mut tokio::process::Child, signal: i32) {
    let Some(root) = child.id().map(|pid| pid as i32) else {
        return;
    };
    let mut tree = descendants(root);
    tree.push(root);
    let send = |pids: &[i32], signal: i32| {
        for &pid in pids {
            unsafe { libc::kill(pid, signal) };
        }
    };

    // Ctrl+C in a terminal goes to all of them without our help
    let mut terminate_after = Some(Duration::from_millis(1000));
    if signal != libc::SIGINT {
        send(&tree, signal);
        terminate_after = (signal != libc::SIGTERM).then_some(Duration::from_millis(1000));
    }

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        let _ = child.try_wait();
        tree.retain(|&pid| unsafe { libc::kill(pid, 0) } == 0);
        if tree.is_empty() {
            return;
        }
        if terminate_after.is_some_and(|after| started.elapsed() >= after) {
            send(&tree, libc::SIGTERM);
            terminate_after = None;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    send(&tree, libc::SIGKILL);
    let _ = child.wait().await;
}

/// Lightweight HTTP/1.1 JSON client using hyper.
async fn http_request_json<T: serde::Serialize>(
    method: &str,
    url: &str,
    body: Option<&T>,
) -> Result<serde_json::Value, String> {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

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
        .map_err(|e| format!("failed to contact wt-host daemon at {url}: {e}"))?;

    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();

    let json: serde_json::Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| serde_json::json!({ "raw": String::from_utf8_lossy(&bytes) }));

    if !status.is_success() {
        let msg = json["error"]
            .as_str()
            .map(|s| s.to_string())
            .unwrap_or_else(|| json.to_string());
        return Err(format!("HTTP {}: {msg}", status.as_u16()));
    }

    Ok(json)
}
