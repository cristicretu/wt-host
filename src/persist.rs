use crate::cookie_graph::{BrowserId, CookieEdge, CookieGroup, StoredCookie};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedState {
    pub version: u32,
    pub default_worktree: Option<String>,
    pub cookies: PersistedCookies,
    pub worktrees: Vec<PersistedWorktree>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedCookies {
    pub default_transitive: bool,
    pub groups: BTreeMap<String, CookieGroup>,
    pub links: Vec<CookieEdge>,
    // Deliberately ignore legacy "jars" with no browser ownership.
    #[serde(default)]
    pub browser_jars: BTreeMap<String, BTreeMap<BrowserId, Vec<StoredCookie>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedWorktree {
    pub name: String,
    pub repo: String,
    pub cwd: Option<String>,
    pub command: Vec<String>,
    pub virtual_port: u16,
    pub extra_virtual_ports: Vec<u16>,
    pub idle_timeout_secs: u64,
    pub spoof_localhost: bool,
    pub env: HashMap<String, String>,
}

pub fn default_state_path() -> PathBuf {
    if let Ok(custom) = std::env::var("WT_HOST_STATE_FILE") {
        return PathBuf::from(custom);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".wt-host").join("state.json");
    }
    std::env::temp_dir().join("wt-host-state.json")
}

pub fn load_state(path: &Path) -> Result<Option<PersistedState>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read state {}: {e}", path.display()))?;
    let parsed: PersistedState = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse state {}: {e}", path.display()))?;
    Ok(Some(parsed))
}

pub fn save_state_atomic(path: &Path, state: &PersistedState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| format!("failed to serialize state: {e}"))?;
    let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let tmp = path.with_file_name(format!(".{fname}.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, &bytes).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    // Mode 0600 because persisted cookie jars may hold local dev session cookies.
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to rename state to {}: {e}", path.display())
    })?;
    Ok(())
}
