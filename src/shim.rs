use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const SHIM_BYTES: &[u8] = include_bytes!(env!("WT_SHIM_EMBED_PATH"));
const TRAMPOLINE_BYTES: &[u8] = include_bytes!(env!("WT_TRAMPOLINE_EMBED_PATH"));
const NODE_GUARD_BYTES: &[u8] = include_bytes!("../shim/wt_node_guard.cjs");

/// Common non-SIP runtimes/launchers whose PATH entries should be wrapped via wt-trampoline
/// so DYLD_INSERT_LIBRARIES survives `/bin/sh` and `/usr/bin/env` invocations on macOS.
const TRAMPOLINE_RUNTIMES: &[&str] = &[
    "node", "bun", "deno", "python", "python3", "ruby", "go", "cargo", "php", "java",
];

#[derive(Debug, Clone)]
pub struct ShimAssets {
    pub runtime_dir: PathBuf,
    pub shim_lib_path: PathBuf,
    pub trampoline_bin_path: PathBuf,
    pub trampoline_dir: PathBuf,
    pub node_guard_path: PathBuf,
}

impl ShimAssets {
    /// Materialize the embedded `libwt_shim.{dylib,so}` and `wt-trampoline` binary into
    /// a stable runtime directory (e.g. `~/.wt-host/runtime` or custom `base_dir`), and
    /// create trampoline symlinks ONLY for runtimes that actually exist in `PATH`.
    pub fn materialize(base_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(base_dir)
            .map_err(|e| format!("failed to create {}: {e}", base_dir.display()))?;

        let shim_name = if cfg!(target_os = "macos") {
            "libwt_shim.dylib"
        } else {
            "libwt_shim.so"
        };
        let shim_lib_path = base_dir.join(shim_name);
        let trampoline_bin_path = base_dir.join("wt-trampoline");
        let trampoline_dir = base_dir.join("trampolines");
        let node_guard_path = base_dir.join("wt_node_guard.cjs");

        write_if_changed(&shim_lib_path, SHIM_BYTES)?;
        write_if_changed(&trampoline_bin_path, TRAMPOLINE_BYTES)?;
        write_if_changed(&node_guard_path, NODE_GUARD_BYTES)?;

        fs::create_dir_all(&trampoline_dir)
            .map_err(|e| format!("failed to create {}: {e}", trampoline_dir.display()))?;

        let path_env = std::env::var("PATH").unwrap_or_default();
        for runtime in TRAMPOLINE_RUNTIMES {
            let link_path = trampoline_dir.join(runtime);
            if exists_in_path(runtime, &path_env, &trampoline_dir) {
                if fs::read_link(&link_path).ok().as_ref() != Some(&trampoline_bin_path) {
                    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                    let tmp_link = trampoline_dir.join(format!(
                        ".{runtime}.tmp.{}.{seq}",
                        std::process::id()
                    ));
                    let _ = fs::remove_file(&tmp_link);
                    std::os::unix::fs::symlink(&trampoline_bin_path, &tmp_link).map_err(|e| {
                        format!(
                            "failed to symlink {} -> {}: {e}",
                            tmp_link.display(),
                            trampoline_bin_path.display()
                        )
                    })?;
                    fs::rename(&tmp_link, &link_path).map_err(|e| {
                        let _ = fs::remove_file(&tmp_link);
                        format!(
                            "failed to install symlink {}: {e}",
                            link_path.display()
                        )
                    })?;
                }
            } else if link_path.exists() {
                let _ = fs::remove_file(&link_path);
            }
        }

        Ok(Self {
            runtime_dir: base_dir.to_path_buf(),
            shim_lib_path,
            trampoline_bin_path,
            trampoline_dir,
            node_guard_path,
        })
    }

    /// Build the environment variables to inject into a worktree child process.
    #[allow(clippy::too_many_arguments)]
    pub fn build_child_env(
        &self,
        port_map: &[(u16, u16)],
        virtual_port: u16,
        real_port: u16,
        worktree: &str,
        repo: &str,
        public_url: &str,
        control_url: &str,
        cookie_peers: &[String],
        extra_env: &HashMap<String, String>,
        tld: &str,
        ca_cert_path: Option<&Path>,
    ) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = std::env::vars().collect();
        for (k, v) in extra_env {
            env.insert(k.clone(), v.clone());
        }

        let port_map_str = port_map
            .iter()
            .map(|(v, r)| format!("{v}={r}"))
            .collect::<Vec<_>>()
            .join(",");

        let shim_str = self.shim_lib_path.to_string_lossy().to_string();
        let tramp_dir_str = self.trampoline_dir.to_string_lossy().to_string();

        // Prepend trampoline dir to PATH (avoiding duplicates).
        let current_path = env.get("PATH").cloned().unwrap_or_default();
        let new_path = if current_path
            .split(':')
            .any(|seg| seg == tramp_dir_str.as_str())
        {
            current_path
        } else if current_path.is_empty() {
            tramp_dir_str.clone()
        } else {
            format!("{tramp_dir_str}:{current_path}")
        };

        env.insert("PATH".to_string(), new_path);
        env.insert("PORT".to_string(), virtual_port.to_string());
        env.insert("WT_PORT_MAP".to_string(), port_map_str);
        env.insert("WT_SHIM_DYLIB".to_string(), shim_str.clone());
        env.insert("WT_TRAMPOLINE_DIR".to_string(), tramp_dir_str);

        if cfg!(target_os = "macos") {
            let val = match env.get("DYLD_INSERT_LIBRARIES") {
                Some(existing) if !existing.is_empty() && !existing.contains(&shim_str) => {
                    format!("{shim_str}:{existing}")
                }
                _ => shim_str,
            };
            env.insert("DYLD_INSERT_LIBRARIES".to_string(), val);

            // Fallback guard via NODE_OPTIONS for scripts that invoke `/abs/path/to/node`
            // directly after passing through a SIP-protected shell (/bin/sh).
            let guard_str = self.node_guard_path.to_string_lossy();
            let req_flag = format!("--require {guard_str}");
            let next_node_opts = match env.get("NODE_OPTIONS") {
                Some(existing) if !existing.is_empty() => {
                    if existing.contains(&*guard_str) {
                        existing.clone()
                    } else {
                        format!("{existing} {req_flag}")
                    }
                }
                _ => req_flag,
            };
            env.insert("NODE_OPTIONS".to_string(), next_node_opts);
        } else {
            let val = match env.get("LD_PRELOAD") {
                Some(existing) if !existing.is_empty() && !existing.contains(&shim_str) => {
                    format!("{shim_str}:{existing}")
                }
                _ => shim_str,
            };
            env.insert("LD_PRELOAD".to_string(), val);
        }

        // Agent & app introspection environment variables.
        env.insert("WT_HOST_URL".to_string(), public_url.to_string());
        env.insert("WT_HOST_WORKTREE".to_string(), worktree.to_string());
        env.insert("WT_HOST_REPO".to_string(), repo.to_string());
        env.insert(
            "WT_HOST_COOKIE_PEERS".to_string(),
            cookie_peers.join(","),
        );
        env.insert("WT_HOST_CONTROL_URL".to_string(), control_url.to_string());
        env.insert("WT_HOST_REAL_PORT".to_string(), real_port.to_string());
        env.insert(
            "WT_HOST_VIRTUAL_PORT".to_string(),
            virtual_port.to_string(),
        );

        // Allow Vite 6-8 dev servers to accept `.localhost` (and any custom `--tld`)
        // without editing vite.config.ts, even when spoof_localhost = false.
        let mut vite_hosts: Vec<String> = env
            .get("__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS")
            .map(|s| {
                s.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if !vite_hosts.iter().any(|h| h == ".localhost") {
            vite_hosts.push(".localhost".to_string());
        }
        let clean_tld = tld.trim().trim_matches('.');
        if !clean_tld.is_empty() && clean_tld != "localhost" {
            let dot_tld = format!(".{clean_tld}");
            if !vite_hosts.iter().any(|h| h == &dot_tld) {
                vite_hosts.push(dot_tld);
            }
        }
        env.insert(
            "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS".to_string(),
            vite_hosts.join(","),
        );

        // Trust the wt-host Local Dev CA inside Node.js child processes (SSR fetch to https://...)
        // by setting NODE_EXTRA_CA_CERTS — merging with any pre-existing CA bundle when present.
        if let Some(ca_path) = ca_cert_path {
            if ca_path.is_file() {
                let effective_ca = self.resolve_node_extra_ca(
                    env.get("NODE_EXTRA_CA_CERTS").map(|s| s.as_str()),
                    ca_path,
                );
                env.insert("NODE_EXTRA_CA_CERTS".to_string(), effective_ca);
            }
        }

        env
    }

    fn resolve_node_extra_ca(&self, existing: Option<&str>, wt_ca_path: &Path) -> String {
        let wt_ca_str = wt_ca_path.to_string_lossy().to_string();
        let Some(prev) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
            return wt_ca_str;
        };
        if prev == wt_ca_str {
            return wt_ca_str;
        }
        let Ok(prev_bytes) = fs::read(prev) else {
            return wt_ca_str;
        };
        let Ok(wt_bytes) = fs::read(wt_ca_path) else {
            return prev.to_string();
        };
        let mut merged = Vec::with_capacity(prev_bytes.len() + wt_bytes.len() + 2);
        merged.extend_from_slice(&prev_bytes);
        if !merged.ends_with(b"\n") {
            merged.push(b'\n');
        }
        merged.extend_from_slice(&wt_bytes);
        let hash = fnv1a_64(&merged);
        let bundle_path = self.runtime_dir.join(format!("ca-bundle-{hash:016x}.pem"));
        if write_if_changed(&bundle_path, &merged).is_ok() {
            bundle_path.to_string_lossy().to_string()
        } else {
            wt_ca_str
        }
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Ok(existing) = fs::read(path) {
        if existing == bytes {
            return Ok(());
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("wt_asset");
    let tmp = path.with_file_name(format!(".{fname}.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("failed to chmod {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to rename {}: {e}", path.display())
    })?;
    Ok(())
}

fn exists_in_path(bin: &str, path_env: &str, skip_dir: &Path) -> bool {
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        let d = Path::new(dir);
        if d == skip_dir {
            continue;
        }
        let candidate = d.join(bin);
        if candidate.is_file() {
            if let Ok(meta) = fs::metadata(&candidate) {
                if meta.permissions().mode() & 0o111 != 0 {
                    return true;
                }
            }
        }
    }
    false
}
