use crate::config::WtHostConfig;
use crate::git::detect_git_context;
use crate::persist::default_state_path;
use crate::shim::ShimAssets;
use crate::state::default_runtime_dir;
use crate::tls::{default_cert_dir, LocalCa};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SKILL_MD: &str = include_str!("../SKILL.md");
const LAUNCH_AGENT_LABEL: &str = "dev.wt-host.daemon";

#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub trust_tls: bool,
    pub install_daemon: bool,
    pub install_skills: bool,
    pub proxy_port: u16,
    pub https_port: u16,
    pub control_port: u16,
    pub cert_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupReport {
    pub binary: String,
    pub shim_lib: String,
    pub ca_cert: String,
    pub tls_trusted: Option<bool>,
    pub launch_agent: Option<String>,
    pub installed_skills: Vec<String>,
    pub mcp_config_snippet: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: &'static str, // "ok" | "warn" | "fail"
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

pub fn home_dir() -> Result<PathBuf, String> {
    std::env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| "HOME environment variable is not set".to_string())
}

pub fn launch_agent_path() -> Result<PathBuf, String> {
    Ok(home_dir()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist")))
}

pub fn run_setup(opts: SetupOptions) -> Result<SetupReport, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate wt-host binary: {e}"))?;
    let runtime_dir = default_runtime_dir();
    let shim = ShimAssets::materialize(&runtime_dir)?;

    let cert_dir = opts.cert_dir.unwrap_or_else(default_cert_dir);
    let ca = LocalCa::load_or_create(&cert_dir)?;

    let mut tls_trusted = None;
    if opts.trust_tls {
        tls_trusted = Some(trust_ca_cert(&ca.ca_cert_path)?);
    }

    let mut launch_agent = None;
    if opts.install_daemon && cfg!(target_os = "macos") {
        let plist = install_macos_launch_agent(
            &exe,
            opts.proxy_port,
            opts.https_port,
            opts.control_port,
            &cert_dir,
        )?;
        launch_agent = Some(plist.display().to_string());
    }

    let mut installed_skills = Vec::new();
    if opts.install_skills {
        installed_skills = install_agent_skills()?;
    }

    // Recommend the single shared daemon Streamable HTTP MCP endpoint first (1 process for 50 agents!),
    // with stdio `wt-host mcp` available as a fallback for stdio-only clients.
    let mcp_config_snippet = serde_json::json!({
        "mcpServers": {
            "wt-host": {
                "type": "http",
                "url": format!("http://127.0.0.1:{}/mcp", opts.control_port)
            }
        },
        "stdioFallback": {
            "wt-host": {
                "command": exe.display().to_string(),
                "args": ["mcp"]
            }
        }
    });

    Ok(SetupReport {
        binary: exe.display().to_string(),
        shim_lib: shim.shim_lib_path.display().to_string(),
        ca_cert: ca.ca_cert_path.display().to_string(),
        tls_trusted,
        launch_agent,
        installed_skills,
        mcp_config_snippet,
    })
}

pub fn trust_ca_cert(ca_cert_path: &Path) -> Result<bool, String> {
    if cfg!(target_os = "macos") {
        let home = home_dir()?;
        let keychain = home
            .join("Library")
            .join("Keychains")
            .join("login.keychain-db");
        let status = Command::new("security")
            .args([
                "add-trusted-cert",
                "-r",
                "trustRoot",
                "-k",
                &keychain.to_string_lossy(),
                &ca_cert_path.to_string_lossy(),
            ])
            .status()
            .map_err(|e| format!("failed to run macOS security tool: {e}"))?;
        Ok(status.success())
    } else {
        Ok(false)
    }
}

pub fn install_agent_skills() -> Result<Vec<String>, String> {
    let home = home_dir()?;
    let mut targets = vec![
        home.join(".agents").join("skills").join("wt-host"),
        home.join(".claude").join("skills").join("wt-host"),
    ];
    if home.join(".codex").exists() {
        targets.push(home.join(".codex").join("skills").join("wt-host"));
    }

    let mut installed = Vec::new();
    for dir in targets {
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
        let dest = dir.join("SKILL.md");
        fs::write(&dest, SKILL_MD)
            .map_err(|e| format!("failed to write {}: {e}", dest.display()))?;
        installed.push(dest.display().to_string());
    }
    Ok(installed)
}

fn install_macos_launch_agent(
    exe: &Path,
    proxy_port: u16,
    https_port: u16,
    control_port: u16,
    cert_dir: &Path,
) -> Result<PathBuf, String> {
    let plist_path = launch_agent_path()?;
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }

    let log_dir = home_dir()?.join(".wt-host");
    fs::create_dir_all(&log_dir)
        .map_err(|e| format!("failed to create {}: {e}", log_dir.display()))?;
    let log_path = log_dir.join("daemon.log");

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>daemon</string>
    <string>--port</string>
    <string>{proxy_port}</string>
    <string>--https-port</string>
    <string>{https_port}</string>
    <string>--control-port</string>
    <string>{control_port}</string>
    <string>--cert-dir</string>
    <string>{cert_dir}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
        label = LAUNCH_AGENT_LABEL,
        exe = xml_escape(&exe.to_string_lossy()),
        proxy_port = proxy_port,
        https_port = https_port,
        control_port = control_port,
        cert_dir = xml_escape(&cert_dir.to_string_lossy()),
        log = xml_escape(&log_path.to_string_lossy()),
    );

    fs::write(&plist_path, plist)
        .map_err(|e| format!("failed to write {}: {e}", plist_path.display()))?;

    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    let _ = Command::new("launchctl")
        .args(["bootout", &domain, &plist_path.to_string_lossy()])
        .output();
    let _ = Command::new("launchctl")
        .args(["bootstrap", &domain, &plist_path.to_string_lossy()])
        .output();

    Ok(plist_path)
}

pub fn uninstall_launch_agent(purge: bool) -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    if cfg!(target_os = "macos") {
        let plist_path = launch_agent_path()?;
        if plist_path.exists() {
            let uid = unsafe { libc::getuid() };
            let domain = format!("gui/{uid}");
            let _ = Command::new("launchctl")
                .args(["bootout", &domain, &plist_path.to_string_lossy()])
                .output();
            let _ = fs::remove_file(&plist_path);
            removed.push(plist_path.display().to_string());
        }
    }
    if purge {
        let state_path = default_state_path();
        if state_path.exists() {
            let _ = fs::remove_file(&state_path);
            removed.push(state_path.display().to_string());
        }
    }
    Ok(removed)
}

pub async fn run_doctor(control_url: &str) -> DoctorReport {
    let mut checks = Vec::new();

    // 1. Embedded shim assets
    match ShimAssets::materialize(&default_runtime_dir()) {
        Ok(assets) => checks.push(DoctorCheck {
            name: "shim_assets".to_string(),
            status: "ok",
            detail: format!(
                "shim={}, trampoline={}, node_guard={}",
                assets.shim_lib_path.display(),
                assets.trampoline_bin_path.display(),
                assets.node_guard_path.display()
            ),
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "shim_assets".to_string(),
            status: "fail",
            detail: e,
        }),
    }

    // 2. Daemon health
    let daemon_ok = check_daemon_health(control_url).await;
    match daemon_ok {
        Ok(summary) => checks.push(DoctorCheck {
            name: "daemon".to_string(),
            status: "ok",
            detail: summary,
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "daemon".to_string(),
            status: "warn",
            detail: format!("{e} (auto-starts on `wt-host run`, or run `wt-host setup`)"),
        }),
    }

    // 3. Local CA cert
    let cert_path = default_cert_dir().join("ca-cert.pem");
    if cert_path.exists() {
        checks.push(DoctorCheck {
            name: "local_ca".to_string(),
            status: "ok",
            detail: format!("present at {}", cert_path.display()),
        });
    } else {
        checks.push(DoctorCheck {
            name: "local_ca".to_string(),
            status: "warn",
            detail: "not generated yet (run `wt-host tls trust` or `wt-host setup`)".to_string(),
        });
    }

    // 4. LaunchAgent (macOS)
    if cfg!(target_os = "macos") {
        if let Ok(plist) = launch_agent_path() {
            if plist.exists() {
                checks.push(DoctorCheck {
                    name: "launch_agent".to_string(),
                    status: "ok",
                    detail: format!("installed at {}", plist.display()),
                });
            } else {
                checks.push(DoctorCheck {
                    name: "launch_agent".to_string(),
                    status: "warn",
                    detail: "not installed (optional; run `wt-host setup` for login auto-start)"
                        .to_string(),
                });
            }
        }
    }

    // 5. Agent skills
    if let Ok(home) = home_dir() {
        let skill = home
            .join(".agents")
            .join("skills")
            .join("wt-host")
            .join("SKILL.md");
        if skill.exists() {
            checks.push(DoctorCheck {
                name: "agent_skill".to_string(),
                status: "ok",
                detail: format!("installed at {}", skill.display()),
            });
        } else {
            checks.push(DoctorCheck {
                name: "agent_skill".to_string(),
                status: "warn",
                detail: "not installed (run `wt-host setup` to install for Claude/Codex/Diri)"
                    .to_string(),
            });
        }
    }

    // 6. Current git context & wt-host.toml discovery
    if let Ok(cwd) = std::env::current_dir() {
        let git_info = detect_git_context(&cwd)
            .map(|g| format!("repo={}, worktree={}", g.repo, g.worktree))
            .unwrap_or_else(|| "not inside a git repo".to_string());
        let cfg_info = WtHostConfig::discover(&cwd)
            .map(|(p, c)| {
                format!(
                    "config={} (repo={}, extra_ports={:?})",
                    p.display(),
                    c.repo,
                    c.extra_virtual_ports
                )
            })
            .unwrap_or_else(|| "no wt-host.toml in parent dirs".to_string());
        checks.push(DoctorCheck {
            name: "workspace_context".to_string(),
            status: "ok",
            detail: format!("{git_info}; {cfg_info}"),
        });
    }

    let ok = !checks.iter().any(|c| c.status == "fail");
    DoctorReport { ok, checks }
}

async fn check_daemon_health(control_url: &str) -> Result<String, String> {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let req = http::Request::builder()
        .method("GET")
        .uri(format!("{}/api/status", control_url.trim_end_matches('/')))
        .body(Full::new(Bytes::new()))
        .map_err(|e| e.to_string())?;
    let resp = client
        .request(req)
        .await
        .map_err(|e| format!("unreachable at {control_url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    let val: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let wt_count = val["worktrees"].as_array().map(|a| a.len()).unwrap_or(0);
    let http_port = val["proxy_port"].as_u64().unwrap_or(3000);
    let https_port = val["https_port"].as_u64();
    Ok(format!(
        "running at {control_url} (http=:{http_port}, https={:?}, worktrees={wt_count})",
        https_port
    ))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
