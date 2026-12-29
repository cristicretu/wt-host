use crate::config::WtHostConfig;
use crate::cookie_graph::{CookieFilter, CookieGraph, CookieGraphSnapshot};
use crate::oauth::{OAuthRouter, PendingOAuthSummary};
use crate::shim::ShimAssets;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify, RwLock};

const MAX_LOG_LINES: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeStatus {
    Sleeping,
    Waking,
    Running,
    External,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterWorktreeRequest {
    pub name: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default = "default_virtual_port")]
    pub virtual_port: u16,
    #[serde(default)]
    pub extra_virtual_ports: Vec<u16>,
    /// Optional explicit real port (for externally-managed worktrees or tests).
    #[serde(default)]
    pub real_port: Option<u16>,
    #[serde(default)]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub spoof_localhost: Option<bool>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub start_now: bool,
}

fn default_virtual_port() -> u16 {
    3000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeSnapshot {
    pub name: String,
    pub repo: String,
    pub host: String,
    pub public_url: String,
    pub status: WorktreeStatus,
    pub virtual_port: u16,
    pub real_port: u16,
    pub port_map: Vec<(u16, u16)>,
    pub spoof_localhost: bool,
    pub idle_timeout_secs: u64,
    pub pid: Option<u32>,
    pub cwd: Option<String>,
    pub command: Vec<String>,
    pub cookie_peers: Vec<String>,
    pub active_connections: u64,
    pub requests_total: u64,
    pub last_activity_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonMetricsSnapshot {
    pub requests_total: u64,
    pub wakes_total: u64,
    pub sleeps_total: u64,
    pub oauth_callbacks_routed: u64,
    pub websocket_upgrades: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub repo: String,
    pub proxy_port: u16,
    pub control_port: u16,
    pub control_url: String,
    pub default_worktree: Option<String>,
    pub metrics: DaemonMetricsSnapshot,
    pub worktrees: Vec<WorktreeSnapshot>,
    pub cookies: CookieGraphSnapshot,
    pub pending_oauth: Vec<PendingOAuthSummary>,
}

pub struct WorktreeEntry {
    pub name: String,
    pub repo: String,
    pub cwd: Option<String>,
    pub command: Vec<String>,
    pub virtual_port: u16,
    pub real_port: u16,
    pub port_map: Vec<(u16, u16)>,
    pub idle_timeout_secs: u64,
    pub spoof_localhost: bool,
    pub env: HashMap<String, String>,
    pub status: RwLock<WorktreeStatus>,
    pub child: Mutex<Option<Child>>,
    pub pid: AtomicU64,
    pub wake_lock: Mutex<()>,
    pub wake_notify: Notify,
    pub active_connections: AtomicU64,
    pub requests_total: AtomicU64,
    pub last_activity_ms: AtomicU64,
    pub logs: Mutex<VecDeque<String>>,
}

impl WorktreeEntry {
    pub fn host(&self) -> String {
        format!("{}.{}.localhost", self.name, self.repo)
    }

    pub fn public_url(&self, proxy_port: u16) -> String {
        if proxy_port == 80 {
            format!("http://{}", self.host())
        } else {
            format!("http://{}:{}", self.host(), proxy_port)
        }
    }

    pub fn touch(&self) {
        self.last_activity_ms
            .store(now_unix_ms(), Ordering::Relaxed);
    }

    pub async fn push_log(&self, line: String) {
        let mut logs = self.logs.lock().await;
        if logs.len() >= MAX_LOG_LINES {
            logs.pop_front();
        }
        logs.push_back(line);
    }
}

pub struct DaemonMetrics {
    pub requests_total: AtomicU64,
    pub wakes_total: AtomicU64,
    pub sleeps_total: AtomicU64,
    pub oauth_callbacks_routed: AtomicU64,
    pub websocket_upgrades: AtomicU64,
}

impl Default for DaemonMetrics {
    fn default() -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            wakes_total: AtomicU64::new(0),
            sleeps_total: AtomicU64::new(0),
            oauth_callbacks_routed: AtomicU64::new(0),
            websocket_upgrades: AtomicU64::new(0),
        }
    }
}

pub struct DaemonState {
    pub repo: String,
    pub proxy_port: u16,
    pub control_port: u16,
    pub spoof_localhost_default: bool,
    pub wake_timeout: Duration,
    pub default_worktree: RwLock<Option<String>>,
    pub shim: ShimAssets,
    pub worktrees: RwLock<BTreeMap<String, Arc<WorktreeEntry>>>,
    pub cookie_graph: RwLock<CookieGraph>,
    pub oauth_router: Mutex<OAuthRouter>,
    pub metrics: DaemonMetrics,
    port_allocator: Mutex<PortAllocator>,
}

struct PortAllocator {
    next_port: u16,
    allocated: HashSet<u16>,
}

impl PortAllocator {
    fn new(start: u16) -> Self {
        Self {
            next_port: start.max(1025),
            allocated: HashSet::new(),
        }
    }

    fn alloc(&mut self) -> Result<u16, String> {
        for _ in 0..20_000 {
            let candidate = self.next_port;
            self.next_port = if self.next_port >= 60_000 {
                41_000
            } else {
                self.next_port + 1
            };
            if self.allocated.contains(&candidate) {
                continue;
            }
            if is_port_free(candidate) {
                self.allocated.insert(candidate);
                return Ok(candidate);
            }
        }
        Err("no free internal ports available".to_string())
    }

    fn reserve(&mut self, port: u16) {
        self.allocated.insert(port);
    }

    fn release(&mut self, port: u16) {
        self.allocated.remove(&port);
    }
}

fn is_port_free(port: u16) -> bool {
    let v4 = TcpListener::bind(("127.0.0.1", port)).is_ok();
    if !v4 {
        return false;
    }
    // Also ensure nothing is already bound exclusively on IPv6 loopback for this port.
    match TcpListener::bind(("::1", port)) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => false,
        Err(_) => true, // IPv6 disabled on host
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn default_runtime_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("WT_HOST_RUNTIME_DIR") {
        return PathBuf::from(custom);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".wt-host").join("runtime");
    }
    std::env::temp_dir().join("wt-host-runtime")
}

impl DaemonState {
    pub fn from_config(cfg: WtHostConfig, runtime_dir: Option<PathBuf>) -> Result<Arc<Self>, String> {
        let dir = runtime_dir.unwrap_or_else(default_runtime_dir);
        let shim = ShimAssets::materialize(&dir)?;

        let mut cookie_graph = CookieGraph::new(cfg.cookies.transitive);
        for (name, g) in cfg.cookies.groups {
            cookie_graph.upsert_group(
                name,
                g.members,
                CookieFilter {
                    only: g.only,
                    exclude: g.exclude,
                },
            );
        }
        for l in cfg.cookies.links {
            cookie_graph.add_link(
                l.from,
                l.to,
                l.bidirectional,
                l.transitive,
                CookieFilter {
                    only: l.only,
                    exclude: l.exclude,
                },
            );
        }

        let state = Arc::new(Self {
            repo: cfg.repo,
            proxy_port: cfg.proxy_port,
            control_port: cfg.control_port,
            spoof_localhost_default: cfg.spoof_localhost,
            wake_timeout: Duration::from_millis(cfg.wake_timeout_ms),
            default_worktree: RwLock::new(cfg.default_worktree),
            shim,
            worktrees: RwLock::new(BTreeMap::new()),
            cookie_graph: RwLock::new(cookie_graph),
            oauth_router: Mutex::new(OAuthRouter::new()),
            metrics: DaemonMetrics::default(),
            port_allocator: Mutex::new(PortAllocator::new(cfg.port_range_start)),
        });

        Ok(state)
    }

    pub fn control_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.control_port)
    }

    pub async fn allocate_ports(
        &self,
        virtual_port: u16,
        extra_virtual_ports: &[u16],
        explicit_real: Option<u16>,
    ) -> Result<(u16, Vec<(u16, u16)>), String> {
        let mut alloc = self.port_allocator.lock().await;
        let primary_real = match explicit_real {
            Some(p) => {
                alloc.reserve(p);
                p
            }
            None => alloc.alloc()?,
        };
        let mut map = vec![(virtual_port, primary_real)];
        for &vp in extra_virtual_ports {
            if vp == virtual_port {
                continue;
            }
            let rp = alloc.alloc()?;
            map.push((vp, rp));
        }
        Ok((primary_real, map))
    }

    pub async fn register_worktree(
        self: &Arc<Self>,
        req: RegisterWorktreeRequest,
    ) -> Result<WorktreeSnapshot, String> {
        let name = normalize_worktree_name(&req.name);
        if name.is_empty() {
            return Err("worktree name cannot be empty".to_string());
        }
        let repo = req
            .repo
            .map(|r| normalize_worktree_name(&r))
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| self.repo.clone());

        // Stop any existing managed worktree of the same name cleanly first.
        if let Some(existing) = self.worktrees.write().await.remove(&name) {
            self.stop_entry(&existing).await;
            let mut alloc = self.port_allocator.lock().await;
            for &(_, rp) in &existing.port_map {
                alloc.release(rp);
            }
        }

        let (real_port, port_map) = self
            .allocate_ports(req.virtual_port, &req.extra_virtual_ports, req.real_port)
            .await?;

        let initial_status = if req.command.is_empty() {
            WorktreeStatus::External
        } else {
            WorktreeStatus::Sleeping
        };

        let entry = Arc::new(WorktreeEntry {
            name: name.clone(),
            repo,
            cwd: req.cwd,
            command: req.command,
            virtual_port: req.virtual_port,
            real_port,
            port_map,
            idle_timeout_secs: req.idle_timeout_secs,
            spoof_localhost: req.spoof_localhost.unwrap_or(self.spoof_localhost_default),
            env: req.env,
            status: RwLock::new(initial_status),
            child: Mutex::new(None),
            pid: AtomicU64::new(0),
            wake_lock: Mutex::new(()),
            wake_notify: Notify::new(),
            active_connections: AtomicU64::new(0),
            requests_total: AtomicU64::new(0),
            last_activity_ms: AtomicU64::new(now_unix_ms()),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES)),
        });

        self.worktrees
            .write()
            .await
            .insert(name.clone(), Arc::clone(&entry));

        if req.start_now && !entry.command.is_empty() {
            self.ensure_awake(&entry).await?;
        }

        Ok(self.snapshot_entry(&entry).await)
    }

    pub async fn remove_worktree(&self, name: &str) -> bool {
        let key = normalize_worktree_name(name);
        let removed = self.worktrees.write().await.remove(&key);
        if let Some(entry) = removed {
            self.stop_entry(&entry).await;
            let mut alloc = self.port_allocator.lock().await;
            for &(_, rp) in &entry.port_map {
                alloc.release(rp);
            }
            return true;
        }
        false
    }

    /// Resolve a Host header (e.g. `feat-auth.anara.localhost:3000` or `feat-auth.localhost:3000`)
    /// into a registered `WorktreeEntry`.
    pub async fn resolve_host(&self, host_header: &str) -> Option<Arc<WorktreeEntry>> {
        let host_no_port = strip_port(host_header).to_ascii_lowercase();
        let wts = self.worktrees.read().await;

        // 1. Exact `<name>.<repo>.localhost` match
        for entry in wts.values() {
            if entry.host().eq_ignore_ascii_case(&host_no_port) {
                return Some(Arc::clone(entry));
            }
        }

        // 2. Short `<name>.localhost` match
        if let Some(prefix) = host_no_port.strip_suffix(".localhost") {
            if let Some(entry) = wts.get(prefix) {
                return Some(Arc::clone(entry));
            }
            // Also support `<branch>.<any-repo>.localhost` if branch name uniquely matches
            if let Some((first_label, _)) = prefix.split_once('.') {
                if let Some(entry) = wts.get(first_label) {
                    return Some(Arc::clone(entry));
                }
            }
        }

        None
    }

    pub async fn get_worktree(&self, name: &str) -> Option<Arc<WorktreeEntry>> {
        let key = normalize_worktree_name(name);
        self.worktrees.read().await.get(&key).cloned()
    }

    /// Ensure a managed worktree process is running and accepting TCP connections.
    /// Single-flight per worktree: concurrent requests wait cleanly for the same boot!
    pub async fn ensure_awake(
        self: &Arc<Self>,
        entry: &Arc<WorktreeEntry>,
    ) -> Result<(), String> {
        entry.touch();
        {
            let st = *entry.status.read().await;
            if st == WorktreeStatus::Running || st == WorktreeStatus::External {
                // Quick sanity check if a managed child died unexpectedly.
                if st == WorktreeStatus::Running && !self.is_child_alive(entry).await {
                    *entry.status.write().await = WorktreeStatus::Sleeping;
                } else {
                    return Ok(());
                }
            }
        }

        if entry.command.is_empty() {
            return Ok(());
        }

        let _guard = entry.wake_lock.lock().await;
        // Re-check under wake_lock (another request may have just woken it).
        if *entry.status.read().await == WorktreeStatus::Running && self.is_child_alive(entry).await
        {
            return Ok(());
        }

        *entry.status.write().await = WorktreeStatus::Waking;

        let cookie_peers = self.cookie_graph.read().await.peers_for(&entry.name);
        let public_url = entry.public_url(self.proxy_port);
        let child_env = self.shim.build_child_env(
            &entry.port_map,
            entry.virtual_port,
            entry.real_port,
            &entry.name,
            &entry.repo,
            &public_url,
            &self.control_url(),
            &cookie_peers,
            &entry.env,
        );

        let mut cmd = Command::new(&entry.command[0]);
        if entry.command.len() > 1 {
            cmd.args(&entry.command[1..]);
        }
        if let Some(ref cwd) = entry.cwd {
            cmd.current_dir(cwd);
        }
        cmd.env_clear()
            .envs(child_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Place child in its own process group so sleep/stop cleans up the entire tree.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                *entry.status.write().await = WorktreeStatus::Sleeping;
                return Err(format!(
                    "failed to spawn `{}` for worktree `{}`: {e}",
                    entry.command.join(" "),
                    entry.name
                ));
            }
        };

        let pid = child.id().unwrap_or(0);
        entry.pid.store(pid as u64, Ordering::Relaxed);

        if let Some(stdout) = child.stdout.take() {
            let e_clone = Arc::clone(entry);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    e_clone.push_log(format!("[stdout] {line}")).await;
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let e_clone = Arc::clone(entry);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    e_clone.push_log(format!("[stderr] {line}")).await;
                }
            });
        }

        *entry.child.lock().await = Some(child);

        // Wait until real_port accepts TCP connections (IPv4 or IPv6 loopback).
        let deadline = tokio::time::Instant::now() + self.wake_timeout;
        loop {
            if connect_loopback(entry.real_port).await.is_ok() {
                *entry.status.write().await = WorktreeStatus::Running;
                entry.touch();
                self.metrics.wakes_total.fetch_add(1, Ordering::Relaxed);
                entry.wake_notify.notify_waiters();
                return Ok(());
            }

            if !self.is_child_alive(entry).await {
                *entry.status.write().await = WorktreeStatus::Sleeping;
                entry.pid.store(0, Ordering::Relaxed);
                let recent = entry.logs.lock().await.iter().cloned().collect::<Vec<_>>().join("\n");
                return Err(format!(
                    "worktree `{}` exited before listening on virtual :{} (real :{}). Logs:\n{}",
                    entry.name, entry.virtual_port, entry.real_port, recent
                ));
            }

            if tokio::time::Instant::now() >= deadline {
                self.stop_entry(entry).await;
                return Err(format!(
                    "timed out after {}ms waiting for worktree `{}` on real :{}",
                    self.wake_timeout.as_millis(),
                    entry.name,
                    entry.real_port
                ));
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn is_child_alive(&self, entry: &WorktreeEntry) -> bool {
        let mut guard = entry.child.lock().await;
        if let Some(ref mut child) = *guard {
            match child.try_wait() {
                Ok(None) => true,
                _ => {
                    *guard = None;
                    entry.pid.store(0, Ordering::Relaxed);
                    false
                }
            }
        } else {
            false
        }
    }

    /// Gracefully stop a managed worktree process group and transition it to `Sleeping`.
    pub async fn stop_entry(&self, entry: &WorktreeEntry) -> bool {
        let mut child_opt = entry.child.lock().await.take();
        let pid = entry.pid.swap(0, Ordering::Relaxed) as i32;

        let had_proc = child_opt.is_some() || pid > 0;
        if pid > 0 {
            unsafe {
                libc::killpg(pid, libc::SIGTERM);
            }
        }

        if let Some(ref mut child) = child_opt {
            let waited = tokio::time::timeout(Duration::from_millis(1500), child.wait()).await;
            if waited.is_err() {
                if pid > 0 {
                    unsafe {
                        libc::killpg(pid, libc::SIGKILL);
                    }
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }

        if !entry.command.is_empty() {
            *entry.status.write().await = WorktreeStatus::Sleeping;
        }
        if had_proc {
            self.metrics.sleeps_total.fetch_add(1, Ordering::Relaxed);
        }
        had_proc
    }

    /// Background reaper task that sleeps idle managed worktrees cleanly.
    pub fn spawn_idle_reaper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let state = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                let now = now_unix_ms();
                let entries: Vec<Arc<WorktreeEntry>> =
                    state.worktrees.read().await.values().cloned().collect();

                for entry in entries {
                    if entry.idle_timeout_secs == 0 || entry.command.is_empty() {
                        continue;
                    }
                    if *entry.status.read().await != WorktreeStatus::Running {
                        continue;
                    }
                    if entry.active_connections.load(Ordering::Relaxed) > 0 {
                        continue;
                    }
                    let last = entry.last_activity_ms.load(Ordering::Relaxed);
                    if now.saturating_sub(last) >= entry.idle_timeout_secs * 1000 {
                        let _guard = entry.wake_lock.lock().await;
                        // Re-check under wake_lock so we never race with an incoming wake/request.
                        let last2 = entry.last_activity_ms.load(Ordering::Relaxed);
                        if entry.active_connections.load(Ordering::Relaxed) == 0
                            && now_unix_ms().saturating_sub(last2)
                                >= entry.idle_timeout_secs * 1000
                        {
                            state.stop_entry(&entry).await;
                        }
                    }
                }
            }
        })
    }

    pub async fn shutdown_all(&self) {
        let entries: Vec<Arc<WorktreeEntry>> =
            self.worktrees.read().await.values().cloned().collect();
        for entry in entries {
            self.stop_entry(&entry).await;
        }
    }

    pub async fn snapshot_entry(&self, entry: &WorktreeEntry) -> WorktreeSnapshot {
        let status = *entry.status.read().await;
        let pid_val = entry.pid.load(Ordering::Relaxed);
        let cookie_peers = self.cookie_graph.read().await.peers_for(&entry.name);
        WorktreeSnapshot {
            name: entry.name.clone(),
            repo: entry.repo.clone(),
            host: entry.host(),
            public_url: entry.public_url(self.proxy_port),
            status,
            virtual_port: entry.virtual_port,
            real_port: entry.real_port,
            port_map: entry.port_map.clone(),
            spoof_localhost: entry.spoof_localhost,
            idle_timeout_secs: entry.idle_timeout_secs,
            pid: if pid_val > 0 { Some(pid_val as u32) } else { None },
            cwd: entry.cwd.clone(),
            command: entry.command.clone(),
            cookie_peers,
            active_connections: entry.active_connections.load(Ordering::Relaxed),
            requests_total: entry.requests_total.load(Ordering::Relaxed),
            last_activity_unix_ms: entry.last_activity_ms.load(Ordering::Relaxed),
        }
    }

    pub async fn status_snapshot(&self) -> StatusResponse {
        let entries: Vec<Arc<WorktreeEntry>> =
            self.worktrees.read().await.values().cloned().collect();
        let mut worktrees = Vec::with_capacity(entries.len());
        for e in entries {
            worktrees.push(self.snapshot_entry(&e).await);
        }
        let cookies = self.cookie_graph.read().await.snapshot();
        let pending_oauth = self.oauth_router.lock().await.summaries();
        StatusResponse {
            repo: self.repo.clone(),
            proxy_port: self.proxy_port,
            control_port: self.control_port,
            control_url: self.control_url(),
            default_worktree: self.default_worktree.read().await.clone(),
            metrics: DaemonMetricsSnapshot {
                requests_total: self.metrics.requests_total.load(Ordering::Relaxed),
                wakes_total: self.metrics.wakes_total.load(Ordering::Relaxed),
                sleeps_total: self.metrics.sleeps_total.load(Ordering::Relaxed),
                oauth_callbacks_routed: self.metrics.oauth_callbacks_routed.load(Ordering::Relaxed),
                websocket_upgrades: self.metrics.websocket_upgrades.load(Ordering::Relaxed),
            },
            worktrees,
            cookies,
            pending_oauth,
        }
    }
}

pub fn normalize_worktree_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

pub fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        // IPv6 literal like [::1]:3000
        host.split(']').next().unwrap_or(host).trim_start_matches('[')
    } else {
        host.split(':').next().unwrap_or(host)
    }
}

/// Connect to a backend listening on either IPv4 `127.0.0.1` or IPv6 `[::1]`.
pub async fn connect_loopback(port: u16) -> std::io::Result<TcpStream> {
    match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(s) => {
            let _ = s.set_nodelay(true);
            Ok(s)
        }
        Err(v4_err) => match TcpStream::connect(("::1", port)).await {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                Ok(s)
            }
            Err(_) => Err(v4_err),
        },
    }
}
