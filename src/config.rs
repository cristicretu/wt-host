use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WtHostConfig {
    #[serde(default = "default_repo")]
    pub repo: String,
    #[serde(default = "default_tld")]
    pub tld: String,
    #[serde(default = "default_proxy_port")]
    pub proxy_port: u16,
    #[serde(default)]
    pub https_port: Option<u16>,
    #[serde(default = "default_control_port")]
    pub control_port: u16,
    #[serde(default = "default_port_range_start")]
    pub port_range_start: u16,
    #[serde(default = "default_virtual_port")]
    pub default_virtual_port: u16,
    #[serde(default)]
    pub extra_virtual_ports: Vec<u16>,
    #[serde(default = "default_true")]
    pub spoof_localhost: bool,
    #[serde(default = "default_wake_timeout_ms")]
    pub wake_timeout_ms: u64,
    #[serde(default)]
    pub default_worktree: Option<String>,
    #[serde(default = "default_true")]
    pub persist: bool,
    #[serde(default)]
    pub state_file: Option<String>,
    #[serde(default)]
    pub cert_dir: Option<String>,
    #[serde(default)]
    pub cookies: CookieConfig,
    #[serde(default)]
    pub worktrees: HashMap<String, WorktreeConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CookieConfig {
    #[serde(default)]
    pub transitive: bool,
    #[serde(default)]
    pub groups: HashMap<String, CookieGroupConfig>,
    #[serde(default)]
    pub links: Vec<CookieLinkConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CookieGroupConfig {
    pub members: Vec<String>,
    #[serde(default)]
    pub only: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CookieLinkConfig {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub bidirectional: bool,
    #[serde(default)]
    pub transitive: Option<bool>,
    #[serde(default)]
    pub only: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeConfig {
    pub cwd: Option<String>,
    pub command: Vec<String>,
    #[serde(default = "default_virtual_port")]
    pub virtual_port: u16,
    #[serde(default)]
    pub extra_virtual_ports: Vec<u16>,
    #[serde(default)]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default)]
    pub spoof_localhost: Option<bool>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

fn default_repo() -> String {
    "app".to_string()
}

fn default_tld() -> String {
    "localhost".to_string()
}

pub fn normalize_tld(raw: &str) -> String {
    let cleaned = raw.trim().trim_matches('.').to_ascii_lowercase();
    if cleaned.is_empty() {
        "localhost".to_string()
    } else {
        cleaned
    }
}

fn default_proxy_port() -> u16 {
    3000
}

fn default_control_port() -> u16 {
    47300
}

fn default_port_range_start() -> u16 {
    41000
}

fn default_virtual_port() -> u16 {
    3000
}

fn default_wake_timeout_ms() -> u64 {
    30_000
}

fn default_true() -> bool {
    true
}

impl Default for WtHostConfig {
    fn default() -> Self {
        Self {
            repo: default_repo(),
            tld: default_tld(),
            proxy_port: default_proxy_port(),
            https_port: None,
            control_port: default_control_port(),
            port_range_start: default_port_range_start(),
            default_virtual_port: default_virtual_port(),
            extra_virtual_ports: Vec::new(),
            spoof_localhost: true,
            wake_timeout_ms: default_wake_timeout_ms(),
            default_worktree: None,
            persist: true,
            state_file: None,
            cert_dir: None,
            cookies: CookieConfig::default(),
            worktrees: HashMap::new(),
        }
    }
}

impl WtHostConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        toml::from_str(&raw).map_err(|e| format!("failed to parse {}: {e}", path.display()))
    }

    /// Walk upward from `start_dir` to find the nearest `wt-host.toml`.
    /// Lets `wt-host run -- pnpm dev` inside `apps/web/` inherit repo-level settings
    /// (such as `repo = "anara"` and `extra_virtual_ports = [42069]`) automatically.
    pub fn discover(start_dir: &Path) -> Option<(PathBuf, Self)> {
        let cur = start_dir
            .canonicalize()
            .ok()
            .unwrap_or_else(|| start_dir.to_path_buf());
        Self::discover_bounded(&cur, None)
    }

    /// Walk upward from an already-canonical `start_dir`, stopping at `stop_at` (e.g. git toplevel)
    /// to avoid unnecessary `stat()` calls on ancestor directories outside the repo.
    pub fn discover_bounded(start_dir: &Path, stop_at: Option<&Path>) -> Option<(PathBuf, Self)> {
        let mut cur = start_dir.to_path_buf();
        loop {
            let candidate = cur.join("wt-host.toml");
            if candidate.is_file() {
                if let Ok(cfg) = Self::load(&candidate) {
                    return Some((candidate, cfg));
                }
            }
            if let Some(boundary) = stop_at {
                if cur == boundary {
                    break;
                }
            }
            if !cur.pop() {
                break;
            }
        }
        None
    }
}
