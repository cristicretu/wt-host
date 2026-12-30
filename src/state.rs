use crate::config::{normalize_tld, WtHostConfig};
use crate::cookie_graph::{
    BorrowedCookieGraphSnapshot, CookieFilter, CookieGraph, CookieGraphSnapshot, WorktreeJarView,
};
use crate::oauth::{OAuthRouter, PendingOAuthSummary};
use crate::persist::{
    default_state_path, load_state, save_state_atomic, PersistedState, PersistedWorktree,
};
use crate::shim::ShimAssets;
use crate::tls::default_cert_dir;
use http::header::HeaderValue;
use http::uri::Authority;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{Ipv6Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify, RwLock};

const MAX_LOG_LINES: usize = 400;

/// Coarse monotonic wall-clock cache (updated every 100ms by the daemon ticker) so
/// `entry.touch()` on the HTTP hot path never invokes `SystemTime::now()` / `gettimeofday`.
static CACHED_NOW_MS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn fast_now_ms() -> u64 {
    let v = CACHED_NOW_MS.load(Ordering::Relaxed);
    if v != 0 {
        v
    } else {
        let now = now_unix_ms();
        CACHED_NOW_MS.store(now, Ordering::Relaxed);
        now
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum WorktreeStatus {
    Sleeping = 0,
    Waking = 1,
    Running = 2,
    External = 3,
}

impl WorktreeStatus {
    #[inline]
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Sleeping,
            1 => Self::Waking,
            2 => Self::Running,
            _ => Self::External,
        }
    }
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
    /// `(virtual, real)` ports of a server that is running already, from its earlier registration.
    /// `wt-host run` sends it when the daemon was restarted under a running server.
    #[serde(default)]
    pub port_map: Vec<(u16, u16)>,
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
    pub https_url: Option<String>,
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
    pub tld: String,
    pub proxy_port: u16,
    pub https_port: Option<u16>,
    pub control_port: u16,
    pub control_url: String,
    pub state_file: Option<String>,
    pub default_worktree: Option<String>,
    pub metrics: DaemonMetricsSnapshot,
    pub worktrees: Vec<WorktreeSnapshot>,
    pub cookies: CookieGraphSnapshot,
    pub pending_oauth: Vec<PendingOAuthSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessPhase {
    WaitingForRoute,
    WaitingForListener,
    WaitingForHttp,
    Ready,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitReadyOptions {
    pub worktree: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub expected_status: Option<u16>,
    #[serde(default = "default_wait_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_true_opt")]
    pub wake: bool,
}

fn default_wait_timeout_ms() -> u64 {
    30_000
}

fn default_true_opt() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadinessResult {
    pub ready: bool,
    pub phase: ReadinessPhase,
    pub worktree: String,
    pub host: Option<String>,
    pub public_url: Option<String>,
    pub https_url: Option<String>,
    pub status: Option<WorktreeStatus>,
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
    pub timed_out: bool,
    pub detail: String,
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

    // Precomputed hot-path constants (zero per-request format!/HeaderValue/Authority allocations)
    pub host_str: String,
    pub public_origin_str: String,
    pub public_origin_hv: HeaderValue,
    pub https_origin_str: Option<String>,
    pub https_origin_hv: Option<HeaderValue>,
    pub virtual_host_str: String,
    pub virtual_host_hv: HeaderValue,
    pub virtual_origin_str: String,
    pub virtual_origin_hv: HeaderValue,
    pub worktree_name_hv: HeaderValue,
    pub upstream_authority: Authority,

    // Lock-free hot-path runtime state
    status: AtomicU8,
    pub jar_view: StdRwLock<Option<Arc<WorktreeJarView>>>,
    pub has_dirty_cookies: AtomicBool,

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
    #[inline]
    pub fn host(&self) -> &str {
        &self.host_str
    }

    #[inline]
    pub fn public_url(&self) -> &str {
        &self.public_origin_str
    }

    #[inline]
    pub fn status_fast(&self) -> WorktreeStatus {
        WorktreeStatus::from_u8(self.status.load(Ordering::Acquire))
    }

    #[inline]
    pub fn set_status(&self, st: WorktreeStatus) {
        self.status.store(st as u8, Ordering::Release);
    }

    #[inline]
    pub fn touch(&self) {
        self.last_activity_ms
            .store(fast_now_ms(), Ordering::Relaxed);
    }

    #[inline]
    pub fn load_jar_view(&self) -> Option<Arc<WorktreeJarView>> {
        self.jar_view.read().ok().and_then(|g| g.clone())
    }

    pub fn store_jar_view(&self, view: Option<WorktreeJarView>) {
        let dirty = view.as_ref().map(|v| v.has_dirty).unwrap_or(false);
        self.has_dirty_cookies.store(dirty, Ordering::Release);
        if let Ok(mut guard) = self.jar_view.write() {
            *guard = view.map(Arc::new);
        }
    }

    pub async fn push_log(&self, line: String) {
        let mut logs = self.logs.lock().await;
        if logs.len() >= MAX_LOG_LINES {
            logs.pop_front();
        }
        logs.push_back(line);
    }
}

#[derive(Default)]
struct RouteTable {
    by_host: HashMap<String, Arc<WorktreeEntry>>,
    by_name: HashMap<String, Arc<WorktreeEntry>>,
    ordered: Vec<Arc<WorktreeEntry>>,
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
    pub tld: String,
    pub tld_dot_suffix: String,
    pub proxy_port: u16,
    pub https_port: Option<u16>,
    pub control_port: u16,
    pub control_url_str: String,
    pub ca_cert_path: PathBuf,
    pub spoof_localhost_default: bool,
    pub wake_timeout: Duration,
    pub default_worktree: RwLock<Option<String>>,
    pub state_path: Option<PathBuf>,
    pub state_file_str: Option<String>,
    persist_dirty: AtomicBool,
    pub shim: ShimAssets,
    pub worktrees: RwLock<BTreeMap<String, Arc<WorktreeEntry>>>,
    routes: StdRwLock<Arc<RouteTable>>,
    pub cookie_graph: RwLock<CookieGraph>,
    pub oauth_router: Mutex<OAuthRouter>,
    pub metrics: DaemonMetrics,
    port_allocator: Mutex<PortAllocator>,
    /// Differs for every start of the daemon.
    pub instance: String,
    /// Set when `wt-host run` started this daemon by itself: how, so that it can do so again after a crash.
    pub auto_started: OnceLock<AutoStarted>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoStarted {
    pub args: Vec<String>,
    pub cwd: PathBuf,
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
    let loopback = [
        SocketAddr::from(([127, 0, 0, 1], port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ];
    // Binding to loopback works on macOS while a server listens on all addresses (Node's default),
    // so ask whether someone answers first.
    let answers = |addr| std::net::TcpStream::connect_timeout(addr, Duration::from_millis(100)).is_ok();
    if loopback.iter().any(answers) {
        return false;
    }
    let v4 = TcpListener::bind(loopback[0]).is_ok();
    if !v4 {
        return false;
    }
    // Also ensure nothing is already bound exclusively on IPv6 loopback for this port.
    match TcpListener::bind(loopback[1]) {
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
        CACHED_NOW_MS.store(now_unix_ms(), Ordering::Relaxed);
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

        let state_path = if cfg.persist {
            Some(
                cfg.state_file
                    .as_ref()
                    .map(PathBuf::from)
                    .unwrap_or_else(default_state_path),
            )
        } else {
            None
        };

        let control_url_str = format!("http://127.0.0.1:{}", cfg.control_port);
        let state_file_str = state_path.as_ref().map(|p| p.display().to_string());
        let tld = normalize_tld(&cfg.tld);
        let tld_dot_suffix = format!(".{tld}");
        let ca_cert_path = cfg
            .cert_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(default_cert_dir)
            .join("ca-cert.pem");

        let state = Arc::new(Self {
            repo: cfg.repo,
            tld,
            tld_dot_suffix,
            proxy_port: cfg.proxy_port,
            https_port: cfg.https_port,
            control_port: cfg.control_port,
            control_url_str,
            ca_cert_path,
            spoof_localhost_default: cfg.spoof_localhost,
            wake_timeout: Duration::from_millis(cfg.wake_timeout_ms),
            default_worktree: RwLock::new(cfg.default_worktree),
            state_path,
            state_file_str,
            persist_dirty: AtomicBool::new(false),
            shim,
            worktrees: RwLock::new(BTreeMap::new()),
            routes: StdRwLock::new(Arc::new(RouteTable::default())),
            cookie_graph: RwLock::new(cookie_graph),
            oauth_router: Mutex::new(OAuthRouter::new()),
            metrics: DaemonMetrics::default(),
            port_allocator: Mutex::new(PortAllocator::new(cfg.port_range_start)),
            instance: format!("{}-{}", std::process::id(), now_unix_ms()),
            auto_started: OnceLock::new(),
        });

        Ok(state)
    }

    #[inline]
    pub fn mark_persist_dirty(&self) {
        if self.state_path.is_some() {
            self.persist_dirty.store(true, Ordering::Release);
        }
    }

    pub async fn restore_persisted_state(self: &Arc<Self>) -> Result<(), String> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        let Some(persisted) = load_state(path)? else {
            return Ok(());
        };

        if self.default_worktree.read().await.is_none() && persisted.default_worktree.is_some() {
            *self.default_worktree.write().await = persisted.default_worktree;
        }

        let affected = {
            let mut graph = self.cookie_graph.write().await;
            graph.import_persisted(persisted.cookies)
        };

        for wt in persisted.worktrees {
            if wt.command.is_empty() {
                continue;
            }
            let _ = self
                .register_worktree(RegisterWorktreeRequest {
                    name: wt.name,
                    repo: Some(wt.repo),
                    cwd: wt.cwd,
                    command: wt.command,
                    virtual_port: wt.virtual_port,
                    extra_virtual_ports: wt.extra_virtual_ports,
                    real_port: None,
                    port_map: vec![],
                    idle_timeout_secs: wt.idle_timeout_secs,
                    spoof_localhost: Some(wt.spoof_localhost),
                    env: wt.env,
                    start_now: false,
                })
                .await;
        }

        if !affected.is_empty() {
            let graph = self.cookie_graph.read().await;
            self.refresh_jar_views_with_graph(&graph, &affected);
        }

        // Clear dirty flag set during restore so we don't immediately rewrite identical state.
        self.persist_dirty.store(false, Ordering::Release);
        Ok(())
    }

    pub async fn flush_persisted_state(&self) {
        let Some(ref path) = self.state_path else {
            return;
        };
        if !self.persist_dirty.swap(false, Ordering::AcqRel) {
            return;
        }

        let default_worktree = self.default_worktree.read().await.clone();
        let cookies = self.cookie_graph.read().await.export_persisted();
        let worktrees: Vec<PersistedWorktree> = self
            .worktrees
            .read()
            .await
            .values()
            .filter(|e| !e.command.is_empty())
            .map(|e| PersistedWorktree {
                name: e.name.clone(),
                repo: e.repo.clone(),
                cwd: e.cwd.clone(),
                command: e.command.clone(),
                virtual_port: e.virtual_port,
                extra_virtual_ports: e
                    .port_map
                    .iter()
                    .skip(1)
                    .map(|(vp, _)| *vp)
                    .collect(),
                idle_timeout_secs: e.idle_timeout_secs,
                spoof_localhost: e.spoof_localhost,
                env: e.env.clone(),
            })
            .collect();

        let snapshot = PersistedState {
            version: 1,
            default_worktree,
            cookies,
            worktrees,
        };
        let _ = save_state_atomic(path, &snapshot);
    }

    #[inline]
    pub fn control_url(&self) -> String {
        self.control_url_str.clone()
    }

    fn rebuild_route_table(&self, wts: &BTreeMap<String, Arc<WorktreeEntry>>) {
        let mut by_host = HashMap::with_capacity(wts.len());
        let mut by_name = HashMap::with_capacity(wts.len());
        let mut ordered = Vec::with_capacity(wts.len());
        for (k, entry) in wts {
            by_host.insert(entry.host_str.clone(), Arc::clone(entry));
            by_name.insert(k.clone(), Arc::clone(entry));
            ordered.push(Arc::clone(entry));
        }
        if let Ok(mut guard) = self.routes.write() {
            *guard = Arc::new(RouteTable {
                by_host,
                by_name,
                ordered,
            });
        }
    }

    /// Refresh the lock-free per-worktree `WorktreeJarView` cache for specific worktree names
    /// while holding a reference to `CookieGraph`.
    pub fn refresh_jar_views_with_graph(&self, graph: &CookieGraph, names: &[String]) {
        let table = match self.routes.read() {
            Ok(g) => Arc::clone(&g),
            Err(_) => return,
        };
        for name in names {
            if let Some(entry) = table.by_name.get(name) {
                entry.store_jar_view(graph.build_jar_view(name));
            }
        }
    }

    pub async fn clear_worktree_jar(&self, worktree: &str) {
        let key = normalize_worktree_name(worktree);
        let mut graph = self.cookie_graph.write().await;
        graph.clear_jar(&key);
        self.refresh_jar_views_with_graph(&graph, &[key]);
        self.mark_persist_dirty();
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
        let prev = {
            let mut wts = self.worktrees.write().await;
            let removed = wts.remove(&name);
            if removed.is_some() {
                self.rebuild_route_table(&wts);
            }
            removed
        };
        if let Some(existing) = prev {
            self.stop_entry(&existing).await;
            let mut alloc = self.port_allocator.lock().await;
            for &(_, rp) in &existing.port_map {
                alloc.release(rp);
            }
        }

        let running_on = req.port_map.iter().find(|(vp, _)| *vp == req.virtual_port);
        let (real_port, port_map) = match running_on {
            Some(&(_, real_port)) => {
                let mut alloc = self.port_allocator.lock().await;
                for &(_, rp) in &req.port_map {
                    alloc.reserve(rp);
                }
                (real_port, req.port_map.clone())
            }
            None => {
                self.allocate_ports(req.virtual_port, &req.extra_virtual_ports, req.real_port)
                    .await?
            }
        };

        let initial_status = if req.command.is_empty() {
            WorktreeStatus::External
        } else {
            WorktreeStatus::Sleeping
        };

        let host_str = format!("{name}.{repo}.{}", self.tld);
        let public_origin_str = if self.proxy_port == 80 {
            format!("http://{host_str}")
        } else {
            format!("http://{host_str}:{}", self.proxy_port)
        };
        let https_origin_str = self.https_port.map(|hp| {
            if hp == 443 {
                format!("https://{host_str}")
            } else {
                format!("https://{host_str}:{hp}")
            }
        });
        let https_origin_hv = https_origin_str
            .as_ref()
            .and_then(|s| HeaderValue::from_str(s).ok());
        let virtual_host_str = format!("localhost:{}", req.virtual_port);
        let virtual_origin_str = format!("http://{virtual_host_str}");

        let public_origin_hv = HeaderValue::from_str(&public_origin_str)
            .map_err(|e| format!("invalid public origin header: {e}"))?;
        let virtual_host_hv = HeaderValue::from_str(&virtual_host_str)
            .map_err(|e| format!("invalid virtual host header: {e}"))?;
        let virtual_origin_hv = HeaderValue::from_str(&virtual_origin_str)
            .map_err(|e| format!("invalid virtual origin header: {e}"))?;
        let worktree_name_hv = HeaderValue::from_str(&name)
            .map_err(|e| format!("invalid worktree name header: {e}"))?;
        let upstream_authority: Authority = format!("127.0.0.1:{real_port}")
            .parse()
            .map_err(|e| format!("invalid upstream authority: {e}"))?;

        let initial_jar_view = {
            let g = self.cookie_graph.read().await;
            g.build_jar_view(&name)
        };
        let initial_dirty = initial_jar_view.as_ref().map(|v| v.has_dirty).unwrap_or(false);

        let is_managed = !req.command.is_empty();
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
            host_str,
            public_origin_str,
            public_origin_hv,
            https_origin_str,
            https_origin_hv,
            virtual_host_str,
            virtual_host_hv,
            virtual_origin_str,
            virtual_origin_hv,
            worktree_name_hv,
            upstream_authority,
            status: AtomicU8::new(initial_status as u8),
            jar_view: StdRwLock::new(initial_jar_view.map(Arc::new)),
            has_dirty_cookies: AtomicBool::new(initial_dirty),
            child: Mutex::new(None),
            pid: AtomicU64::new(0),
            wake_lock: Mutex::new(()),
            wake_notify: Notify::new(),
            active_connections: AtomicU64::new(0),
            requests_total: AtomicU64::new(0),
            last_activity_ms: AtomicU64::new(now_unix_ms()),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES)),
        });

        {
            let mut wts = self.worktrees.write().await;
            wts.insert(name.clone(), Arc::clone(&entry));
            self.rebuild_route_table(&wts);
        }
        if is_managed {
            self.mark_persist_dirty();
        }

        if req.start_now && !entry.command.is_empty() {
            self.ensure_awake(&entry).await?;
        }

        Ok(self.snapshot_entry(&entry).await)
    }

    pub async fn remove_worktree(&self, name: &str) -> bool {
        let key = normalize_worktree_name(name);
        let removed = {
            let mut wts = self.worktrees.write().await;
            let r = wts.remove(&key);
            if r.is_some() {
                self.rebuild_route_table(&wts);
            }
            r
        };
        if let Some(entry) = removed {
            let was_managed = !entry.command.is_empty();
            self.stop_entry(&entry).await;
            let mut alloc = self.port_allocator.lock().await;
            for &(_, rp) in &entry.port_map {
                alloc.release(rp);
            }
            if was_managed {
                self.mark_persist_dirty();
            }
            return true;
        }
        false
    }

    /// O(1), zero-heap-allocation Host header resolution (stack lowercasing + immutable RouteTable).
    #[inline]
    pub fn resolve_host_fast(&self, host_header: &str) -> Option<Arc<WorktreeEntry>> {
        let host_no_port = strip_port(host_header);
        let bytes = host_no_port.as_bytes();
        let mut stack_buf = [0u8; 256];
        let lower_owned;
        let host_lower: &str = if bytes.len() <= stack_buf.len() {
            for (i, &b) in bytes.iter().enumerate() {
                stack_buf[i] = b.to_ascii_lowercase();
            }
            // Safe because ASCII lowercasing preserves UTF-8 validity.
            unsafe { std::str::from_utf8_unchecked(&stack_buf[..bytes.len()]) }
        } else {
            lower_owned = host_no_port.to_ascii_lowercase();
            &lower_owned
        };

        let table = self.routes.read().ok()?;
        // 1. Exact `<name>.<repo>.localhost` O(1) lookup
        if let Some(entry) = table.by_host.get(host_lower) {
            return Some(Arc::clone(entry));
        }

        // 2. Short `<name>.<tld>` or `<branch>.<any-repo>.<tld>` O(1) lookup
        let prefix = host_lower
            .strip_suffix(self.tld_dot_suffix.as_str())
            .or_else(|| host_lower.strip_suffix(".localhost"));
        if let Some(prefix) = prefix {
            if let Some(entry) = table.by_name.get(prefix) {
                return Some(Arc::clone(entry));
            }
            if let Some((first_label, _)) = prefix.split_once('.') {
                if let Some(entry) = table.by_name.get(first_label) {
                    return Some(Arc::clone(entry));
                }
            }
        }
        None
    }

    pub async fn get_worktree(&self, name: &str) -> Option<Arc<WorktreeEntry>> {
        let key = normalize_worktree_name(name);
        if let Ok(table) = self.routes.read() {
            return table.by_name.get(&key).cloned();
        }
        self.worktrees.read().await.get(&key).cloned()
    }

    /// Ensure a managed worktree process is running and accepting TCP connections.
    /// Hot path (already running): single `AtomicU8::load(Acquire)` (~1ns, zero locks, zero syscalls).
    /// Cold path (sleeping): single-flight under `wake_lock` so concurrent requests share 1 boot.
    pub async fn ensure_awake(
        self: &Arc<Self>,
        entry: &Arc<WorktreeEntry>,
    ) -> Result<(), String> {
        entry.touch();
        let st = entry.status_fast();
        if st == WorktreeStatus::Running || st == WorktreeStatus::External {
            return Ok(());
        }

        if entry.command.is_empty() {
            return Ok(());
        }

        self.wake_entry_slow(entry).await
    }

    /// Called on upstream connect failure for a managed worktree to detect a crashed child and
    /// transparently re-wake it once.
    pub async fn recover_if_dead(self: &Arc<Self>, entry: &Arc<WorktreeEntry>) -> Result<bool, String> {
        if entry.command.is_empty() {
            return Ok(false);
        }
        if !self.is_child_alive(entry).await {
            entry.set_status(WorktreeStatus::Sleeping);
            self.wake_entry_slow(entry).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn wake_entry_slow(
        self: &Arc<Self>,
        entry: &Arc<WorktreeEntry>,
    ) -> Result<(), String> {
        let _guard = entry.wake_lock.lock().await;
        if entry.status_fast() == WorktreeStatus::Running && self.is_child_alive(entry).await {
            return Ok(());
        }

        entry.set_status(WorktreeStatus::Waking);

        let cookie_peers = self.cookie_graph.read().await.peers_for(&entry.name);
        let ca_opt = self.ca_cert_path.is_file().then_some(self.ca_cert_path.as_path());
        let child_env = self.shim.build_child_env(
            &entry.port_map,
            entry.virtual_port,
            entry.real_port,
            &entry.name,
            &entry.repo,
            entry.public_url(),
            &self.control_url(),
            &cookie_peers,
            &entry.env,
            &self.tld,
            ca_opt,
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

        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                entry.set_status(WorktreeStatus::Sleeping);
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

        let deadline = tokio::time::Instant::now() + self.wake_timeout;
        loop {
            if connect_loopback(entry.real_port).await.is_ok() {
                entry.set_status(WorktreeStatus::Running);
                entry.touch();
                self.metrics.wakes_total.fetch_add(1, Ordering::Relaxed);
                entry.wake_notify.notify_waiters();
                return Ok(());
            }

            if !self.is_child_alive(entry).await {
                entry.set_status(WorktreeStatus::Sleeping);
                entry.pid.store(0, Ordering::Relaxed);
                let recent = entry
                    .logs
                    .lock()
                    .await
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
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
            entry.set_status(WorktreeStatus::Sleeping);
        }
        if had_proc {
            self.metrics.sleeps_total.fetch_add(1, Ordering::Relaxed);
        }
        had_proc
    }

    /// Background ticker: refreshes coarse wall clock every 100ms (avoiding per-request clock
    /// syscalls) and runs the idle-sleep + crashed-child reaper every 1s.
    pub fn spawn_idle_reaper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let state = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            let mut ticks: u64 = 0;
            loop {
                interval.tick().await;
                let now = now_unix_ms();
                CACHED_NOW_MS.store(now, Ordering::Relaxed);
                ticks += 1;
                if ticks % 5 == 0 {
                    state.flush_persisted_state().await;
                }
                if ticks % 10 != 0 {
                    continue;
                }

                let entries: Vec<Arc<WorktreeEntry>> =
                    state.worktrees.read().await.values().cloned().collect();

                for entry in entries {
                    if entry.command.is_empty() {
                        continue;
                    }
                    if entry.status_fast() != WorktreeStatus::Running {
                        continue;
                    }
                    // Detect unexpected child exit in background without paying waitpid on requests.
                    if !state.is_child_alive(&entry).await {
                        entry.set_status(WorktreeStatus::Sleeping);
                        continue;
                    }
                    if entry.idle_timeout_secs == 0 {
                        continue;
                    }
                    if entry.active_connections.load(Ordering::Relaxed) > 0 {
                        continue;
                    }
                    let last = entry.last_activity_ms.load(Ordering::Relaxed);
                    if now.saturating_sub(last) >= entry.idle_timeout_secs * 1000 {
                        let _guard = entry.wake_lock.lock().await;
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
        self.flush_persisted_state().await;
        let entries: Vec<Arc<WorktreeEntry>> =
            self.worktrees.read().await.values().cloned().collect();
        for entry in entries {
            self.stop_entry(&entry).await;
        }
    }

    pub async fn snapshot_entry(&self, entry: &WorktreeEntry) -> WorktreeSnapshot {
        let graph = self.cookie_graph.read().await;
        self.snapshot_entry_with_graph(entry, &graph)
    }

    pub fn snapshot_entry_with_graph(
        &self,
        entry: &WorktreeEntry,
        graph: &CookieGraph,
    ) -> WorktreeSnapshot {
        let status = entry.status_fast();
        let pid_val = entry.pid.load(Ordering::Relaxed);
        let cookie_peers = graph.peers_for(&entry.name);
        WorktreeSnapshot {
            name: entry.name.clone(),
            repo: entry.repo.clone(),
            host: entry.host_str.clone(),
            public_url: entry.public_origin_str.clone(),
            https_url: entry.https_origin_str.clone(),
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

    /// Serialize live `StatusResponse` JSON directly into `writer` from borrowed `&WorktreeEntry`
    /// fields — zero per-worktree String/Vec clones and lock-free route-table read, producing
    /// byte-for-byte identical JSON schema to `serde_json::to_writer(w, &self.status_snapshot().await)`.
    pub async fn write_status_json<W: std::io::Write>(&self, writer: W) -> Result<(), serde_json::Error> {
        #[derive(Serialize)]
        struct BorrowedWorktree<'a> {
            name: &'a str,
            repo: &'a str,
            host: &'a str,
            public_url: &'a str,
            https_url: Option<&'a str>,
            status: WorktreeStatus,
            virtual_port: u16,
            real_port: u16,
            port_map: &'a [(u16, u16)],
            spoof_localhost: bool,
            idle_timeout_secs: u64,
            pid: Option<u32>,
            cwd: Option<&'a str>,
            command: &'a [String],
            cookie_peers: Vec<String>,
            active_connections: u64,
            requests_total: u64,
            last_activity_unix_ms: u64,
        }

        #[derive(Serialize)]
        struct BorrowedStatus<'a> {
            repo: &'a str,
            tld: &'a str,
            proxy_port: u16,
            https_port: Option<u16>,
            control_port: u16,
            control_url: &'a str,
            state_file: Option<&'a str>,
            default_worktree: Option<&'a str>,
            metrics: DaemonMetricsSnapshot,
            worktrees: Vec<BorrowedWorktree<'a>>,
            cookies: BorrowedCookieGraphSnapshot<'a>,
            pending_oauth: &'a [PendingOAuthSummary],
        }

        // O(1) Arc clone of immutable RouteTable — zero async lock on worktrees!
        let table = self
            .routes
            .read()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|_| Arc::new(RouteTable::default()));
        let default_wt = self.default_worktree.read().await.clone();
        let pending_oauth = self.oauth_router.lock().await.summaries();

        let graph = self.cookie_graph.read().await;
        let mut worktrees = Vec::with_capacity(table.ordered.len());
        for e in &table.ordered {
            let pid_val = e.pid.load(Ordering::Relaxed);
            worktrees.push(BorrowedWorktree {
                name: &e.name,
                repo: &e.repo,
                host: &e.host_str,
                public_url: &e.public_origin_str,
                https_url: e.https_origin_str.as_deref(),
                status: e.status_fast(),
                virtual_port: e.virtual_port,
                real_port: e.real_port,
                port_map: &e.port_map,
                spoof_localhost: e.spoof_localhost,
                idle_timeout_secs: e.idle_timeout_secs,
                pid: if pid_val > 0 { Some(pid_val as u32) } else { None },
                cwd: e.cwd.as_deref(),
                command: &e.command,
                cookie_peers: graph.peers_for(&e.name),
                active_connections: e.active_connections.load(Ordering::Relaxed),
                requests_total: e.requests_total.load(Ordering::Relaxed),
                last_activity_unix_ms: e.last_activity_ms.load(Ordering::Relaxed),
            });
        }

        let borrowed = BorrowedStatus {
            repo: &self.repo,
            tld: &self.tld,
            proxy_port: self.proxy_port,
            https_port: self.https_port,
            control_port: self.control_port,
            control_url: &self.control_url_str,
            state_file: self.state_file_str.as_deref(),
            default_worktree: default_wt.as_deref(),
            metrics: DaemonMetricsSnapshot {
                requests_total: self.metrics.requests_total.load(Ordering::Relaxed),
                wakes_total: self.metrics.wakes_total.load(Ordering::Relaxed),
                sleeps_total: self.metrics.sleeps_total.load(Ordering::Relaxed),
                oauth_callbacks_routed: self.metrics.oauth_callbacks_routed.load(Ordering::Relaxed),
                websocket_upgrades: self.metrics.websocket_upgrades.load(Ordering::Relaxed),
            },
            worktrees,
            cookies: graph.borrowed_snapshot(),
            pending_oauth: &pending_oauth,
        };

        serde_json::to_writer(writer, &borrowed)
    }

    pub async fn status_snapshot(&self) -> StatusResponse {
        let entries: Vec<Arc<WorktreeEntry>> =
            self.worktrees.read().await.values().cloned().collect();
        // Acquire cookie_graph read lock ONCE for all W worktrees instead of W+1 times!
        let (worktrees, cookies) = {
            let graph = self.cookie_graph.read().await;
            let mut list = Vec::with_capacity(entries.len());
            for e in &entries {
                list.push(self.snapshot_entry_with_graph(e, &graph));
            }
            (list, graph.snapshot())
        };
        let pending_oauth = self.oauth_router.lock().await.summaries();
        StatusResponse {
            repo: self.repo.clone(),
            tld: self.tld.clone(),
            proxy_port: self.proxy_port,
            https_port: self.https_port,
            control_port: self.control_port,
            control_url: self.control_url(),
            state_file: self.state_path.as_ref().map(|p| p.display().to_string()),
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

    /// Explicit readiness state machine for AI agents and scripts:
    /// `waiting_for_route` -> `waiting_for_listener` -> `waiting_for_http` -> `ready`.
    pub async fn wait_ready(self: &Arc<Self>, opts: WaitReadyOptions) -> ReadinessResult {
        let started = tokio::time::Instant::now();
        let timeout = Duration::from_millis(opts.timeout_ms.max(1));
        let deadline = started + timeout;
        let normalized = normalize_worktree_name(&opts.worktree);
        let want_http = opts.path.is_some() || opts.expected_status.is_some();
        let probe_path = opts
            .path
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("/");

        let mut last_phase;
        let mut last_http_status: Option<u16> = None;
        let mut last_detail;
        let mut woke_attempted = false;

        loop {
            let entry_opt = self.get_worktree(&normalized).await;
            if let Some(entry) = entry_opt {
                if opts.wake
                    && !woke_attempted
                    && !entry.command.is_empty()
                    && entry.status_fast() == WorktreeStatus::Sleeping
                {
                    woke_attempted = true;
                    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if !rem.is_zero() {
                        let _ = tokio::time::timeout(rem, self.ensure_awake(&entry)).await;
                    }
                }

                last_phase = ReadinessPhase::WaitingForListener;
                match connect_loopback(entry.real_port).await {
                    Ok(mut stream) => {
                        if !want_http {
                            return ReadinessResult {
                                ready: true,
                                phase: ReadinessPhase::Ready,
                                worktree: entry.name.clone(),
                                host: Some(entry.host_str.clone()),
                                public_url: Some(entry.public_origin_str.clone()),
                                https_url: entry.https_origin_str.clone(),
                                status: Some(entry.status_fast()),
                                http_status: None,
                                elapsed_ms: started.elapsed().as_millis() as u64,
                                timed_out: false,
                                detail: format!("{} is listening on :{}", entry.public_origin_str, entry.real_port),
                            };
                        }

                        last_phase = ReadinessPhase::WaitingForHttp;
                        let probe_rem = deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .min(Duration::from_secs(2));
                        match probe_http_status(&mut stream, entry.virtual_port, probe_path, probe_rem).await {
                            Ok(code) => {
                                last_http_status = Some(code);
                                let ok = match opts.expected_status {
                                    Some(exp) => code == exp,
                                    None => code < 500,
                                };
                                if ok {
                                    return ReadinessResult {
                                        ready: true,
                                        phase: ReadinessPhase::Ready,
                                        worktree: entry.name.clone(),
                                        host: Some(entry.host_str.clone()),
                                        public_url: Some(entry.public_origin_str.clone()),
                                        https_url: entry.https_origin_str.clone(),
                                        status: Some(entry.status_fast()),
                                        http_status: Some(code),
                                        elapsed_ms: started.elapsed().as_millis() as u64,
                                        timed_out: false,
                                        detail: format!("HTTP {code} on {}{probe_path}", entry.public_origin_str),
                                    };
                                }
                                last_detail = format!("HTTP {code} on {probe_path} (waiting for expected status)");
                            }
                            Err(e) => {
                                last_detail = format!("HTTP probe failed on {probe_path}: {e}");
                            }
                        }
                    }
                    Err(e) => {
                        last_detail = format!("waiting for listener on 127.0.0.1:{}: {e}", entry.real_port);
                    }
                }

                if tokio::time::Instant::now() >= deadline {
                    return ReadinessResult {
                        ready: false,
                        phase: last_phase,
                        worktree: entry.name.clone(),
                        host: Some(entry.host_str.clone()),
                        public_url: Some(entry.public_origin_str.clone()),
                        https_url: entry.https_origin_str.clone(),
                        status: Some(entry.status_fast()),
                        http_status: last_http_status,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        timed_out: true,
                        detail: last_detail,
                    };
                }
            } else {
                last_phase = ReadinessPhase::WaitingForRoute;
                last_detail = format!("waiting for worktree '{normalized}' to be registered");
                if tokio::time::Instant::now() >= deadline {
                    return ReadinessResult {
                        ready: false,
                        phase: last_phase,
                        worktree: normalized,
                        host: None,
                        public_url: None,
                        https_url: None,
                        status: None,
                        http_status: None,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        timed_out: true,
                        detail: last_detail,
                    };
                }
            }

            let sleep_ms = if last_phase == ReadinessPhase::WaitingForHttp { 100 } else { 50 };
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                continue;
            }
            tokio::time::sleep(rem.min(Duration::from_millis(sleep_ms))).await;
        }
    }
}

async fn probe_http_status(
    stream: &mut TcpStream,
    virtual_port: u16,
    path: &str,
    timeout: Duration,
) -> Result<u16, String> {
    let clean_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let req = format!(
        "GET {clean_path} HTTP/1.1\r\nHost: localhost:{virtual_port}\r\nConnection: close\r\nUser-Agent: wt-host-probe\r\n\r\n"
    );
    tokio::time::timeout(timeout, async {
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut buf = [0u8; 256];
        let n = stream.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("empty HTTP response".to_string());
        }
        let line = std::str::from_utf8(&buf[..n])
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("");
        let code_str = line.split_whitespace().nth(1).unwrap_or("");
        code_str
            .parse::<u16>()
            .map_err(|_| format!("invalid HTTP status line: {line:?}"))
    })
    .await
    .map_err(|_| "HTTP probe timed out".to_string())?
}

/// Normalize a branch or worktree name into a valid RFC 1035 DNS label (<= 63 chars).
/// Long branch names (e.g. `feat/truncate-user-message-in-chat-with-show-more-expand-...`) are
/// deterministically truncated to 56 chars + `-` + 6-hex-char FNV-1a hash so browsers never
/// reject the subdomain.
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
    if out.len() <= 63 {
        return out;
    }
    let mut hash: u32 = 2166136261;
    for b in out.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    let prefix = out[..56].trim_end_matches('-');
    format!("{prefix}-{:06x}", hash & 0x00ff_ffff)
}

#[inline]
pub fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_is_taken_however_the_server_listens() {
        for addr in ["127.0.0.1:0", "0.0.0.0:0", "[::1]:0", "[::]:0"] {
            let server = TcpListener::bind(addr).unwrap();
            let port = server.local_addr().unwrap().port();
            assert!(!is_port_free(port), "{addr}");
        }
        assert!((45_000..45_050).any(is_port_free));
    }
}
