use bytes::BytesMut;
use http::header::HeaderValue;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Glob matching supporting `*` (0+ chars) and `?` (1 char).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CookieFilter {
    #[serde(default)]
    pub only: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

impl CookieFilter {
    pub fn matches(&self, cookie_name: &str) -> bool {
        if !self.only.is_empty() && !self.only.iter().any(|pat| glob_match(pat, cookie_name)) {
            return false;
        }
        if self.exclude.iter().any(|pat| glob_match(pat, cookie_name)) {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CookieEdge {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub transitive: Option<bool>,
    #[serde(default)]
    pub filter: CookieFilter,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CookieGroup {
    pub name: String,
    pub members: BTreeSet<String>,
    #[serde(default)]
    pub filter: CookieFilter,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredCookie {
    pub name: String,
    pub value: String,
    pub path: String,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: Option<String>,
    pub partitioned: bool,
    pub max_age: Option<i64>,
    pub expires_raw: Option<String>,
    pub expires_at_secs: Option<u64>,
    pub deleted: bool,
    pub version: u64,
    pub source_worktree: String,
    /// True when synced from a peer or restored from disk and not yet emitted via Set-Cookie to this worktree's browser.
    pub dirty_for_browser: bool,
}

impl StoredCookie {
    pub fn is_expired(&self, now_secs: u64) -> bool {
        if self.deleted {
            return true;
        }
        if let Some(ma) = self.max_age {
            if ma <= 0 {
                return true;
            }
        }
        if let Some(exp) = self.expires_at_secs {
            if exp <= now_secs {
                return true;
            }
        }
        false
    }

    pub fn path_matches(&self, req_path: &str) -> bool {
        if self.path.is_empty() || self.path == "/" {
            return true;
        }
        if req_path == self.path {
            return true;
        }
        if self.path.ends_with('/') {
            req_path.starts_with(&self.path)
        } else {
            req_path.starts_with(&self.path)
                && req_path.as_bytes().get(self.path.len()) == Some(&b'/')
        }
    }

    /// Serialize as a host-only `Set-Cookie` header (intentionally omitting `Domain=`
    /// so browsers never bleed cookies across worktree subdomains and `__Host-` stays valid).
    pub fn to_set_cookie_header(&self) -> String {
        let mut out = String::with_capacity(self.name.len() + self.value.len() + 64);
        out.push_str(&self.name);
        out.push('=');
        if !self.deleted {
            out.push_str(&self.value);
        }

        // __Host- cookies MUST have Path=/ and Secure and NO Domain.
        let is_host_prefix = self.name.starts_with("__Host-");
        let is_secure_prefix = self.name.starts_with("__Secure-");

        if is_host_prefix {
            out.push_str("; Path=/");
        } else if !self.path.is_empty() {
            out.push_str("; Path=");
            out.push_str(&self.path);
        }

        if self.deleted {
            out.push_str("; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT");
        } else {
            if let Some(ma) = self.max_age {
                out.push_str("; Max-Age=");
                out.push_str(&ma.to_string());
            }
            if let Some(ref exp) = self.expires_raw {
                out.push_str("; Expires=");
                out.push_str(exp);
            }
        }

        if self.http_only {
            out.push_str("; HttpOnly");
        }
        if self.secure || is_host_prefix || is_secure_prefix {
            out.push_str("; Secure");
        }
        if let Some(ref ss) = self.same_site {
            out.push_str("; SameSite=");
            out.push_str(ss);
        }
        if self.partitioned {
            out.push_str("; Partitioned");
        }

        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CookieGraphSnapshot {
    pub default_transitive: bool,
    pub groups: Vec<CookieGroup>,
    pub links: Vec<CookieEdge>,
    pub jars: BTreeMap<String, Vec<CookieSummary>>,
}

/// Zero-clone borrowed view of `CookieGraph` with identical JSON wire format to `CookieGraphSnapshot`.
#[derive(Serialize)]
pub struct BorrowedCookieGraphSnapshot<'a> {
    pub default_transitive: bool,
    pub groups: Vec<&'a CookieGroup>,
    pub links: &'a [CookieEdge],
    pub jars: BTreeMap<&'a str, Vec<BorrowedCookieSummary<'a>>>,
}

#[derive(Serialize)]
pub struct BorrowedCookieSummary<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub deleted: bool,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: Option<&'a str>,
    pub version: u64,
    pub source_worktree: &'a str,
    pub dirty_for_browser: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CookieSummary {
    pub name: String,
    pub path: String,
    pub deleted: bool,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: Option<String>,
    pub version: u64,
    pub source_worktree: String,
    pub dirty_for_browser: bool,
}

pub type BrowserId = u128;
pub const BROWSER_COOKIE: &str = "wt_host_browser";
type Jar = BTreeMap<(String, String), StoredCookie>;

#[derive(Debug, Default)]
pub struct CookieGraph {
    pub default_transitive: bool,
    pub groups: BTreeMap<String, CookieGroup>,
    pub links: Vec<CookieEdge>,
    /// Graph rules are shared. Values and pending browser updates are private to each profile.
    jars: HashMap<String, BTreeMap<BrowserId, Jar>>,
    clock: u64,
}

impl CookieGraph {
    pub fn new(default_transitive: bool) -> Self {
        Self {
            default_transitive,
            groups: BTreeMap::new(),
            links: Vec::new(),
            jars: HashMap::new(),
            clock: 0,
        }
    }

    fn next_version(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    pub fn set_isolated(&mut self) {
        self.groups.clear();
        self.links.clear();
    }

    pub fn set_default_transitive(&mut self, transitive: bool) {
        self.default_transitive = transitive;
    }

    pub fn upsert_group(&mut self, name: String, members: Vec<String>, filter: CookieFilter) {
        let member_set: BTreeSet<String> = members.into_iter().collect();
        self.groups.insert(
            name.clone(),
            CookieGroup {
                name,
                members: member_set,
                filter,
            },
        );
    }

    pub fn remove_group(&mut self, name: &str) -> bool {
        self.groups.remove(name).is_some()
    }

    pub fn add_link(
        &mut self,
        from: String,
        to: String,
        bidirectional: bool,
        transitive: Option<bool>,
        filter: CookieFilter,
    ) {
        self.upsert_directed_edge(from.clone(), to.clone(), transitive, filter.clone());
        if bidirectional {
            self.upsert_directed_edge(to, from, transitive, filter);
        }
    }

    fn upsert_directed_edge(
        &mut self,
        from: String,
        to: String,
        transitive: Option<bool>,
        filter: CookieFilter,
    ) {
        if from == to {
            return;
        }
        if let Some(existing) = self
            .links
            .iter_mut()
            .find(|e| e.from == from && e.to == to)
        {
            existing.transitive = transitive;
            existing.filter = filter;
        } else {
            self.links.push(CookieEdge {
                from,
                to,
                transitive,
                filter,
            });
        }
    }

    pub fn remove_link(&mut self, from: &str, to: &str, bidirectional: bool) -> usize {
        let before = self.links.len();
        self.links.retain(|e| {
            let match_fwd = e.from == from && e.to == to;
            let match_rev = bidirectional && e.from == to && e.to == from;
            !(match_fwd || match_rev)
        });
        before - self.links.len()
    }

    pub fn clear_jar(&mut self, worktree: &str) {
        self.jars.remove(worktree);
    }

    pub fn jar_views(&self, worktree: &str) -> HashMap<BrowserId, Arc<WorktreeJarView>> {
        self.jars
            .get(worktree)
            .into_iter()
            .flat_map(|jars| jars.keys())
            .filter_map(|&id| self.build_jar_view(worktree, id).map(|v| (id, Arc::new(v))))
            .collect()
    }

    /// Build a compact immutable read-optimized snapshot of a single worktree's jar
    /// so hot-path HTTP requests can merge cookies without touching the global CookieGraph lock.
    pub fn build_jar_view(&self, worktree: &str, browser: BrowserId) -> Option<WorktreeJarView> {
        let jar = self.jars.get(worktree)?.get(&browser)?;
        if jar.is_empty() {
            return None;
        }
        let mut entries: Vec<JarViewEntry> = jar
            .values()
            .map(|c| JarViewEntry {
                name: c.name.clone(),
                value: c.value.clone(),
                path: c.path.clone(),
                deleted: c.deleted || matches!(c.max_age, Some(ma) if ma <= 0),
                expires_at_secs: c.expires_at_secs,
                version: c.version,
            })
            .collect();

        // Sort so for any cookie name, the highest-specificity path and newest version comes first.
        entries.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| b.path.len().cmp(&a.path.len()))
                .then_with(|| b.version.cmp(&a.version))
        });

        let has_any_expires = entries.iter().any(|e| !e.deleted && e.expires_at_secs.is_some());
        let has_dirty = jar.values().any(|c| c.dirty_for_browser);
        let all_root_path = entries.iter().all(|e| e.path.is_empty() || e.path == "/");

        Some(WorktreeJarView {
            entries,
            has_any_expires,
            has_dirty,
            all_root_path,
        })
    }

    /// Returns all peers that receive cookies from `worktree` (for agent introspection).
    #[inline]
    pub fn peers_for(&self, worktree: &str) -> Vec<String> {
        if self.groups.is_empty() && self.links.is_empty() {
            return Vec::new();
        }
        let mut peers = BTreeSet::new();
        // Direct group peers
        for g in self.groups.values() {
            if g.members.contains(worktree) {
                for m in &g.members {
                    if m != worktree {
                        peers.insert(m.clone());
                    }
                }
            }
        }
        // Graph link targets (ignoring cookie name filters for high-level topology display)
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        visited.insert(worktree.to_string());
        queue.push_back((worktree.to_string(), 0usize));

        while let Some((curr, depth)) = queue.pop_front() {
            for edge in &self.links {
                if edge.from != curr {
                    continue;
                }
                let is_trans = edge.transitive.unwrap_or(self.default_transitive);
                if depth == 0 || is_trans {
                    peers.insert(edge.to.clone());
                    if is_trans && visited.insert(edge.to.clone()) {
                        queue.push_back((edge.to.clone(), depth + 1));
                    }
                }
            }
            // If transitive traversal passes through a group, include group peers too.
            if depth > 0 && self.default_transitive {
                for g in self.groups.values() {
                    if g.members.contains(&curr) {
                        for m in &g.members {
                            if m != worktree {
                                peers.insert(m.clone());
                                if visited.insert(m.clone()) {
                                    queue.push_back((m.clone(), depth + 1));
                                }
                            }
                        }
                    }
                }
            }
        }

        peers.into_iter().collect()
    }

    /// Compute exact propagation targets for a specific `cookie_name` written on `origin`.
    pub fn propagation_targets(&self, origin: &str, cookie_name: &str) -> Vec<String> {
        let mut targets = BTreeSet::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(origin.to_string());
        queue.push_back((origin.to_string(), 0usize));

        while let Some((curr, depth)) = queue.pop_front() {
            // 1. Groups containing `curr`
            for g in self.groups.values() {
                if g.members.contains(&curr) && g.filter.matches(cookie_name) {
                    if depth == 0 || self.default_transitive {
                        for m in &g.members {
                            if m != origin {
                                targets.insert(m.clone());
                                if self.default_transitive && visited.insert(m.clone()) {
                                    queue.push_back((m.clone(), depth + 1));
                                }
                            }
                        }
                    }
                }
            }

            // 2. Explicit directed links from `curr`
            for edge in &self.links {
                if edge.from != curr || !edge.filter.matches(cookie_name) {
                    continue;
                }
                let is_trans = edge.transitive.unwrap_or(self.default_transitive);
                if depth == 0 {
                    if edge.to != origin {
                        targets.insert(edge.to.clone());
                        if is_trans && visited.insert(edge.to.clone()) {
                            queue.push_back((edge.to.clone(), depth + 1));
                        }
                    }
                } else if is_trans && edge.to != origin {
                    targets.insert(edge.to.clone());
                    if visited.insert(edge.to.clone()) {
                        queue.push_back((edge.to.clone(), depth + 1));
                    }
                }
            }
        }

        targets.into_iter().collect()
    }

    /// Ingest a backend `Set-Cookie` header for `worktree`.
    /// Returns `(sanitized_set_cookie_header, affected_worktree_names)`.
    pub fn ingest_set_cookie_with_affected(
        &mut self,
        worktree: &str,
        browser: BrowserId,
        raw_header: &str,
    ) -> Option<(String, Vec<String>)> {
        let now = now_unix_secs();
        let mut parsed = parse_set_cookie(raw_header, now)?;
        let version = self.next_version();
        if parsed.deleted {
            // Persist only the deletion, even if the server echoed the old credential.
            parsed.value.clear();
        }
        parsed.version = version;
        parsed.source_worktree = worktree.to_string();

        let sanitized = parsed.to_set_cookie_header();
        let key = (parsed.name.clone(), parsed.path.clone());

        self.jars
            .entry(worktree.to_string())
            .or_default()
            .entry(browser)
            .or_default()
            .insert(key.clone(), parsed.clone());

        let mut affected = vec![worktree.to_string()];

        // Propagate across Cookie Graph edges.
        let targets = self.propagation_targets(worktree, &parsed.name);
        for target in targets {
            let jar = self
                .jars
                .entry(target.clone())
                .or_default()
                .entry(browser)
                .or_default();
            let should_write = match jar.get(&key) {
                Some(existing) => existing.version < version,
                None => true,
            };
            if should_write {
                let mut synced = parsed.clone();
                synced.dirty_for_browser = true;
                jar.insert(key.clone(), synced);
                affected.push(target);
            }
        }

        Some((sanitized, affected))
    }

    pub fn ingest_set_cookie(
        &mut self,
        worktree: &str,
        browser: BrowserId,
        raw_header: &str,
    ) -> Option<String> {
        self.ingest_set_cookie_with_affected(worktree, browser, raw_header)
            .map(|(s, _)| s)
    }

    /// Fast check to avoid locking/parsing work when a worktree has no stored cookies.
    pub fn has_jar_entries(&self, worktree: &str) -> bool {
        self.jars
            .get(worktree)
            .map(|j| !j.is_empty())
            .unwrap_or(false)
    }

    /// Merge incoming browser `Cookie` header with `worktree`'s authoritative server-side jar.
    /// Returns `Some(merged_cookie_header)` if any cookies should be sent upstream, or `None` if empty.
    pub fn build_upstream_cookie_header(
        &self,
        worktree: &str,
        browser: BrowserId,
        req_path: &str,
        browser_cookie_header: Option<&str>,
    ) -> Option<String> {
        let jar = self.jars.get(worktree).and_then(|jars| jars.get(&browser));
        if jar.map(|j| j.is_empty()).unwrap_or(true) {
            return browser_cookie_header.map(|s| s.to_string());
        }

        let now = now_unix_secs();
        // Preserve insertion order for browser cookies.
        let mut ordered: Vec<(String, String)> = Vec::new();
        if let Some(raw) = browser_cookie_header {
            for part in raw.split(';') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once('=') {
                    let k = k.trim().to_string();
                    let v = v.trim().to_string();
                    if let Some(slot) = ordered.iter_mut().find(|(ek, _)| ek == &k) {
                        slot.1 = v;
                    } else {
                        ordered.push((k, v));
                    }
                }
            }
        }

        // Apply jar entries whose path matches req_path (if multiple paths match same cookie name,
        // longer/more specific path wins, tie-broken by higher version).
        let mut best_per_name: BTreeMap<&str, &StoredCookie> = BTreeMap::new();
        if let Some(jar) = jar {
            for cookie in jar.values() {
                if !cookie.path_matches(req_path) {
                    continue;
                }
                match best_per_name.get(cookie.name.as_str()) {
                    Some(prev) => {
                        let more_specific = cookie.path.len() > prev.path.len();
                        let same_path_newer =
                            cookie.path.len() == prev.path.len() && cookie.version > prev.version;
                        if more_specific || same_path_newer {
                            best_per_name.insert(cookie.name.as_str(), cookie);
                        }
                    }
                    None => {
                        best_per_name.insert(cookie.name.as_str(), cookie);
                    }
                }
            }
        }

        for (name, entry) in best_per_name {
            if entry.deleted || entry.is_expired(now) {
                ordered.retain(|(k, _)| k != name);
            } else if let Some(slot) = ordered.iter_mut().find(|(k, _)| k == name) {
                slot.1 = entry.value.clone();
            } else {
                ordered.push((entry.name.clone(), entry.value.clone()));
            }
        }

        if ordered.is_empty() {
            return None;
        }

        let joined = ordered
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        Some(joined)
    }

    /// Collect any dirty synced cookies for `worktree` so the proxy can emit `Set-Cookie`
    /// headers to sync the browser's jar/DevTools, skipping any `(name, path)` that the backend
    /// already emitted in this exact response.
    pub fn drain_dirty_set_cookies(
        &mut self,
        worktree: &str,
        browser: BrowserId,
        already_emitted_names: &HashSet<String>,
    ) -> Vec<String> {
        let Some(jar) = self
            .jars
            .get_mut(worktree)
            .and_then(|jars| jars.get_mut(&browser))
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for cookie in jar.values_mut() {
            if cookie.dirty_for_browser {
                cookie.dirty_for_browser = false;
                if !already_emitted_names.contains(&cookie.name) {
                    out.push(cookie.to_set_cookie_header());
                }
            }
        }
        out
    }

    pub fn snapshot(&self) -> CookieGraphSnapshot {
        let mut jars = BTreeMap::new();
        for (wt, jar) in &self.jars {
            let list = jar
                .values()
                .flat_map(|cookies| cookies.values())
                .map(|c| CookieSummary {
                    name: c.name.clone(),
                    path: c.path.clone(),
                    deleted: c.deleted,
                    http_only: c.http_only,
                    secure: c.secure,
                    same_site: c.same_site.clone(),
                    version: c.version,
                    source_worktree: c.source_worktree.clone(),
                    dirty_for_browser: c.dirty_for_browser,
                })
                .collect();
            jars.insert(wt.clone(), list);
        }

        CookieGraphSnapshot {
            default_transitive: self.default_transitive,
            groups: self.groups.values().cloned().collect(),
            links: self.links.clone(),
            jars,
        }
    }

    /// Borrowed zero-String-clone snapshot with byte-for-byte identical JSON wire format.
    pub fn borrowed_snapshot(&self) -> BorrowedCookieGraphSnapshot<'_> {
        let mut jars = BTreeMap::new();
        for (wt, jar) in &self.jars {
            let list = jar
                .values()
                .flat_map(|cookies| cookies.values())
                .map(|c| BorrowedCookieSummary {
                    name: &c.name,
                    path: &c.path,
                    deleted: c.deleted,
                    http_only: c.http_only,
                    secure: c.secure,
                    same_site: c.same_site.as_deref(),
                    version: c.version,
                    source_worktree: &c.source_worktree,
                    dirty_for_browser: c.dirty_for_browser,
                })
                .collect();
            jars.insert(wt.as_str(), list);
        }

        BorrowedCookieGraphSnapshot {
            default_transitive: self.default_transitive,
            groups: self.groups.values().collect(),
            links: &self.links,
            jars,
        }
    }

    pub fn export_persisted(&self) -> crate::persist::PersistedCookies {
        let now = now_unix_secs();
        let mut browser_jars = BTreeMap::new();
        for (wt, profiles) in &self.jars {
            for (&browser, jar) in profiles {
                // Keep tombstones so a stale peer cookie cannot resurrect a logout after restart.
                let cookies: Vec<_> = jar
                    .values()
                    .filter(|c| c.deleted || !c.is_expired(now))
                    .cloned()
                    .collect();
                if !cookies.is_empty() {
                    browser_jars
                        .entry(wt.clone())
                        .or_insert_with(BTreeMap::new)
                        .insert(browser, cookies);
                }
            }
        }
        crate::persist::PersistedCookies {
            default_transitive: self.default_transitive,
            groups: self.groups.clone(),
            links: self.links.clone(),
            browser_jars,
        }
    }

    pub fn import_persisted(&mut self, persisted: crate::persist::PersistedCookies) {
        let now = now_unix_secs();
        self.default_transitive = persisted.default_transitive;
        for (name, g) in persisted.groups {
            self.groups.insert(name, g);
        }
        for edge in persisted.links {
            self.upsert_directed_edge(edge.from, edge.to, edge.transitive, edge.filter);
        }
        for (wt, profiles) in persisted.browser_jars {
            for (browser, cookies) in profiles {
                for mut c in cookies {
                    if !c.deleted && c.is_expired(now) {
                        continue;
                    }
                    self.clock = self.clock.max(c.version);
                    c.dirty_for_browser = true;
                    self.jars
                        .entry(wt.clone())
                        .or_default()
                        .entry(browser)
                        .or_default()
                        .insert((c.name.clone(), c.path.clone()), c);
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct JarViewEntry {
    pub name: String,
    pub value: String,
    pub path: String,
    pub deleted: bool,
    pub expires_at_secs: Option<u64>,
    pub version: u64,
}

impl JarViewEntry {
    #[inline]
    fn path_matches(&self, req_path: &str) -> bool {
        if self.path.is_empty() || self.path == "/" {
            return true;
        }
        if req_path == self.path {
            return true;
        }
        if self.path.ends_with('/') {
            req_path.starts_with(&self.path)
        } else {
            req_path.starts_with(&self.path)
                && req_path.as_bytes().get(self.path.len()) == Some(&b'/')
        }
    }

    #[inline]
    fn is_dead(&self, now_secs: u64) -> bool {
        if self.deleted {
            return true;
        }
        if let Some(exp) = self.expires_at_secs {
            return exp <= now_secs;
        }
        false
    }
}

/// Lock-free read-optimized snapshot of one worktree's authoritative cookie jar.
#[derive(Debug, Clone)]
pub struct WorktreeJarView {
    pub entries: Vec<JarViewEntry>,
    pub has_any_expires: bool,
    pub has_dirty: bool,
    pub all_root_path: bool,
}

impl WorktreeJarView {
    /// Merge an incoming browser `Cookie` header with this worktree's jar snapshot directly into
    /// a `HeaderValue` (1 single `BytesMut` allocation, zero intermediate `Vec`/`String` allocs
    /// for <=32 browser cookies on root-path jars).
    pub fn merge_cookie_header_hv(
        &self,
        req_path: &str,
        browser_cookie_header: Option<&str>,
    ) -> Option<HeaderValue> {
        let now = if self.has_any_expires {
            now_unix_secs()
        } else {
            0
        };

        // Fast path: when all jar entries are Path=/ (99.9% of web apps), `self.entries` already
        // contains at most one entry per name — skip building `active` vec entirely!
        let mut path_filtered: Vec<&JarViewEntry>;
        let active_len: usize;
        let use_all = self.all_root_path;

        if use_all {
            path_filtered = Vec::new();
            active_len = self.entries.len();
        } else {
            path_filtered = Vec::with_capacity(self.entries.len());
            let mut last_name: Option<&str> = None;
            for entry in &self.entries {
                if last_name == Some(entry.name.as_str()) {
                    continue;
                }
                if entry.path_matches(req_path) {
                    path_filtered.push(entry);
                    last_name = Some(entry.name.as_str());
                }
            }
            active_len = path_filtered.len();
        }

        if active_len == 0 {
            return browser_cookie_header.and_then(|s| HeaderValue::from_str(s).ok());
        }

        // Fast path: no browser Cookie header at all.
        let Some(raw) = browser_cookie_header else {
            let mut buf = BytesMut::with_capacity(active_len * 48);
            if use_all {
                for entry in &self.entries {
                    if entry.is_dead(now) {
                        continue;
                    }
                    if !buf.is_empty() {
                        buf.extend_from_slice(b"; ");
                    }
                    buf.extend_from_slice(entry.name.as_bytes());
                    buf.extend_from_slice(b"=");
                    buf.extend_from_slice(entry.value.as_bytes());
                }
            } else {
                for entry in &path_filtered {
                    if entry.is_dead(now) {
                        continue;
                    }
                    if !buf.is_empty() {
                        buf.extend_from_slice(b"; ");
                    }
                    buf.extend_from_slice(entry.name.as_bytes());
                    buf.extend_from_slice(b"=");
                    buf.extend_from_slice(entry.value.as_bytes());
                }
            }
            return if buf.is_empty() {
                None
            } else {
                HeaderValue::from_maybe_shared(buf.freeze()).ok()
            };
        };

        // Stack-backed array for up to 32 browser cookies (zero heap alloc on common path),
        // spilling to a Vec only if a request sends >32 distinct cookies.
        let mut stack: [(&str, &str); 32] = [("", ""); 32];
        let mut stack_len: usize = 0;
        let mut overflow: Vec<(&str, &str)> = Vec::new();
        let mut spilled = false;

        for part in raw.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                if !spilled {
                    if let Some(slot) = stack[..stack_len].iter_mut().find(|(ek, _)| *ek == k) {
                        slot.1 = v;
                    } else if stack_len < stack.len() {
                        stack[stack_len] = (k, v);
                        stack_len += 1;
                    } else {
                        overflow.extend_from_slice(&stack[..stack_len]);
                        overflow.push((k, v));
                        spilled = true;
                    }
                } else if let Some(slot) = overflow.iter_mut().find(|(ek, _)| *ek == k) {
                    slot.1 = v;
                } else {
                    overflow.push((k, v));
                }
            }
        }

        // Apply jar entries onto the borrowed slice list.
        if use_all {
            for entry in &self.entries {
                apply_jar_entry(entry, now, &mut stack, &mut stack_len, &mut overflow, &mut spilled);
            }
        } else {
            for entry in &path_filtered {
                apply_jar_entry(entry, now, &mut stack, &mut stack_len, &mut overflow, &mut spilled);
            }
        }

        let pairs: &[(&str, &str)] = if spilled {
            &overflow
        } else {
            &stack[..stack_len]
        };

        if pairs.is_empty() {
            return None;
        }

        let mut buf = BytesMut::with_capacity(raw.len() + active_len * 48);
        for (i, &(k, v)) in pairs.iter().enumerate() {
            if i > 0 {
                buf.extend_from_slice(b"; ");
            }
            buf.extend_from_slice(k.as_bytes());
            buf.extend_from_slice(b"=");
            buf.extend_from_slice(v.as_bytes());
        }
        HeaderValue::from_maybe_shared(buf.freeze()).ok()
    }

    pub fn merge_cookie_header(
        &self,
        req_path: &str,
        browser_cookie_header: Option<&str>,
    ) -> Option<String> {
        self.merge_cookie_header_hv(req_path, browser_cookie_header)
            .and_then(|hv| hv.to_str().ok().map(|s| s.to_string()))
    }
}

#[inline]
fn apply_jar_entry<'a>(
    entry: &'a JarViewEntry,
    now: u64,
    stack: &mut [(&'a str, &'a str); 32],
    stack_len: &mut usize,
    overflow: &mut Vec<(&'a str, &'a str)>,
    spilled: &mut bool,
) {
    let name = entry.name.as_str();
    let dead = entry.is_dead(now);
    if !*spilled {
        if dead {
            let mut write = 0;
            for read in 0..*stack_len {
                if stack[read].0 != name {
                    stack[write] = stack[read];
                    write += 1;
                }
            }
            *stack_len = write;
        } else if let Some(slot) = stack[..*stack_len].iter_mut().find(|(k, _)| *k == name) {
            slot.1 = entry.value.as_str();
        } else if *stack_len < stack.len() {
            stack[*stack_len] = (name, entry.value.as_str());
            *stack_len += 1;
        } else {
            overflow.extend_from_slice(&stack[..*stack_len]);
            overflow.push((name, entry.value.as_str()));
            *spilled = true;
        }
    } else if dead {
        overflow.retain(|(k, _)| *k != name);
    } else if let Some(slot) = overflow.iter_mut().find(|(k, _)| *k == name) {
        slot.1 = entry.value.as_str();
    } else {
        overflow.push((name, entry.value.as_str()));
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse an RFC 6265 `Set-Cookie` header string into a `StoredCookie`.
pub fn parse_set_cookie(raw: &str, now_secs: u64) -> Option<StoredCookie> {
    let mut parts = raw.split(';');
    let first = parts.next()?.trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim().to_string();
    if name.is_empty() || name == BROWSER_COOKIE {
        return None;
    }
    let value = value.trim().to_string();

    let mut path = "/".to_string();
    let mut http_only = false;
    let mut secure = false;
    let mut same_site = None;
    let mut partitioned = false;
    let mut max_age: Option<i64> = None;
    let mut expires_raw: Option<String> = None;
    let mut expires_at_secs: Option<u64> = None;

    for attr in parts {
        let attr = attr.trim();
        if attr.is_empty() {
            continue;
        }
        if let Some((k, v)) = attr.split_once('=') {
            let k_low = k.trim().to_ascii_lowercase();
            let v = v.trim();
            match k_low.as_str() {
                "path" => {
                    if !v.is_empty() {
                        path = v.to_string();
                    }
                }
                "max-age" => {
                    if let Ok(n) = v.parse::<i64>() {
                        max_age = Some(n);
                    }
                }
                "expires" => {
                    expires_raw = Some(v.to_string());
                    expires_at_secs = parse_http_date_unix(v);
                }
                "samesite" => {
                    let norm = match v.to_ascii_lowercase().as_str() {
                        "strict" => "Strict",
                        "lax" => "Lax",
                        "none" => "None",
                        _ => v,
                    };
                    same_site = Some(norm.to_string());
                }
                "domain" => {
                    // Intentionally ignored so we always enforce host-only isolation
                    // and handle cross-worktree sharing solely via the CookieGraph.
                }
                _ => {}
            }
        } else {
            match attr.to_ascii_lowercase().as_str() {
                "httponly" => http_only = true,
                "secure" => secure = true,
                "partitioned" => partitioned = true,
                _ => {}
            }
        }
    }

    let deleted = match (max_age, expires_at_secs) {
        (Some(ma), _) if ma <= 0 => true,
        (_, Some(exp)) if exp <= now_secs => true,
        _ => false,
    };

    Some(StoredCookie {
        name,
        value,
        path,
        http_only,
        secure,
        same_site,
        partitioned,
        max_age,
        expires_raw,
        expires_at_secs,
        deleted,
        version: 0,
        source_worktree: String::new(),
        dirty_for_browser: false,
    })
}

/// Minimal RFC 7231 / RFC 1123 HTTP-date parser (e.g. `Thu, 01 Jan 1970 00:00:00 GMT`).
/// Returns unix timestamp seconds so expired cookies are cleanly detected as deletions.
fn parse_http_date_unix(s: &str) -> Option<u64> {
    // Format: "Thu, 01 Jan 1970 00:00:00 GMT" or "Thu, 01-Jan-1970 00:00:00 GMT"
    let cleaned = s.replace('-', " ");
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if tokens.len() < 5 {
        return None;
    }
    // Skip leading day-of-week token if it ends with ','
    let idx = if tokens[0].ends_with(',') { 1 } else { 0 };
    if tokens.len() < idx + 4 {
        return None;
    }
    let day: i64 = tokens[idx].parse().ok()?;
    let month: i64 = match tokens[idx + 1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let mut year: i64 = tokens[idx + 2].parse().ok()?;
    if year < 100 {
        year += if year >= 70 { 1900 } else { 2000 };
    }
    let hms: Vec<&str> = tokens[idx + 3].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: i64 = hms[0].parse().ok()?;
    let min: i64 = hms[1].parse().ok()?;
    let sec: i64 = hms[2].parse().ok()?;

    // Howard Hinnant's civil-from-days inverse (exact Gregorian days since 1970-01-01).
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let total = days * 86400 + hour * 3600 + min * 60 + sec;
    if total <= 0 {
        Some(0)
    } else {
        Some(total as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_jars_have_no_owner_but_rules_survive() {
        let old = serde_json::json!({
            "default_transitive": false,
            "groups": {"pair": {"name": "pair", "members": ["a", "b"]}},
            "links": [],
            "jars": {"a": [parse_set_cookie("session=legacy", 0).unwrap()]}
        });
        let mut graph = CookieGraph::default();
        graph.import_persisted(serde_json::from_value(old).unwrap());
        assert_eq!(graph.peers_for("a"), ["b"]);
        assert!(!graph.has_jar_entries("a"));
    }

    #[test]
    fn linked_profiles_keep_separate_updates_and_deletions_across_restart() {
        let mut graph = CookieGraph::default();
        graph.add_link("a".into(), "b".into(), true, None, CookieFilter::default());
        graph.ingest_set_cookie("a", 1, "session=alice; HttpOnly");
        graph.ingest_set_cookie("a", 2, "session=bob; HttpOnly");
        let empty = HashSet::new();
        assert!(graph.drain_dirty_set_cookies("b", 3, &empty).is_empty());
        assert_eq!(
            graph.drain_dirty_set_cookies("b", 1, &empty),
            ["session=alice; Path=/; HttpOnly"]
        );
        assert_eq!(
            graph.drain_dirty_set_cookies("b", 2, &empty),
            ["session=bob; Path=/; HttpOnly"]
        );
        graph.ingest_set_cookie("b", 2, "session=bob; Max-Age=0; HttpOnly");

        let saved = serde_json::to_string(&graph.export_persisted()).unwrap();
        assert!(!saved.contains("bob"));
        let mut restored = CookieGraph::default();
        restored.import_persisted(serde_json::from_str(&saved).unwrap());
        assert_eq!(
            restored
                .build_upstream_cookie_header("a", 1, "/", None)
                .as_deref(),
            Some("session=alice")
        );
        assert_eq!(
            restored.build_upstream_cookie_header("a", 2, "/", Some("session=bob")),
            None
        );
        assert!(restored.drain_dirty_set_cookies("a", 2, &empty)[0].contains("Max-Age=0"));
        assert!(restored.build_jar_view("a", 3).is_none());
    }

    #[test]
    fn isolated_mode_never_leaks() {
        let mut g = CookieGraph::new(false);
        g.ingest_set_cookie("a", 1, "session=tokA; Path=/; HttpOnly; Domain=localhost");
        assert_eq!(
            g.build_upstream_cookie_header("a", 1, "/", None).as_deref(),
            Some("session=tokA")
        );
        assert_eq!(g.build_upstream_cookie_header("b", 1, "/", None), None);
    }

    #[test]
    fn pairwise_groups_share_within_group_only() {
        let mut g = CookieGraph::new(false);
        g.upsert_group("g1".into(), vec!["a".into(), "b".into()], CookieFilter::default());
        g.upsert_group("g2".into(), vec!["c".into(), "d".into()], CookieFilter::default());

        g.ingest_set_cookie("a", 1, "session=tokAB; Path=/; HttpOnly");
        assert_eq!(
            g.build_upstream_cookie_header("b", 1, "/", None).as_deref(),
            Some("session=tokAB")
        );
        assert_eq!(g.build_upstream_cookie_header("c", 1, "/", None), None);
        assert_eq!(g.build_upstream_cookie_header("d", 1, "/", None), None);

        // Logout on b deletes on a
        g.ingest_set_cookie("b", 1, "session=; Path=/; Max-Age=0");
        assert_eq!(
            g.build_upstream_cookie_header("a", 1, "/", Some("session=tokAB")),
            None
        );
    }

    #[test]
    fn chain_non_transitive_vs_transitive() {
        // Non-transitive: A <-> C and C <-> D
        let mut g = CookieGraph::new(false);
        g.add_link("a".into(), "c".into(), true, Some(false), CookieFilter::default());
        g.add_link("c".into(), "d".into(), true, Some(false), CookieFilter::default());

        g.ingest_set_cookie("a", 1, "from_a=1; Path=/");
        assert_eq!(
            g.build_upstream_cookie_header("c", 1, "/", None).as_deref(),
            Some("from_a=1")
        );
        assert_eq!(g.build_upstream_cookie_header("d", 1, "/", None), None);

        g.ingest_set_cookie("c", 1, "from_c=2; Path=/");
        assert!(
            g.build_upstream_cookie_header("a", 1, "/", None)
                .unwrap()
                .contains("from_c=2")
        );
        assert_eq!(
            g.build_upstream_cookie_header("d", 1, "/", None).as_deref(),
            Some("from_c=2")
        );

        g.ingest_set_cookie("d", 1, "from_d=3; Path=/");
        assert!(
            g.build_upstream_cookie_header("c", 1, "/", None)
                .unwrap()
                .contains("from_d=3")
        );
        assert!(
            !g.build_upstream_cookie_header("a", 1, "/", None)
                .unwrap()
                .contains("from_d=3")
        );

        // Transitive: A <-> C and C <-> D
        let mut gt = CookieGraph::new(true);
        gt.add_link("a".into(), "c".into(), true, Some(true), CookieFilter::default());
        gt.add_link("c".into(), "d".into(), true, Some(true), CookieFilter::default());

        gt.ingest_set_cookie("a", 1, "ring=ok; Path=/");
        assert_eq!(
            gt.build_upstream_cookie_header("c", 1, "/", None)
                .as_deref(),
            Some("ring=ok")
        );
        assert_eq!(
            gt.build_upstream_cookie_header("d", 1, "/", None)
                .as_deref(),
            Some("ring=ok")
        );

        // Logout on D deletes from C and A
        gt.ingest_set_cookie("d", 1, "ring=; Path=/; Max-Age=0");
        assert_eq!(
            gt.build_upstream_cookie_header("a", 1, "/", Some("ring=ok")),
            None
        );
        assert_eq!(
            gt.build_upstream_cookie_header("c", 1, "/", Some("ring=ok")),
            None
        );
    }

    #[test]
    fn host_prefix_and_filter_edges() {
        let mut g = CookieGraph::new(false);
        g.add_link(
            "a".into(),
            "b".into(),
            true,
            Some(false),
            CookieFilter {
                only: vec!["better-auth.*".into(), "__Host-*".into()],
                exclude: vec!["better-auth.csrf*".into()],
            },
        );

        let sanitized = g
            .ingest_set_cookie(
                "a",
                1,
                "__Host-session=s1; Path=/; Domain=localhost; HttpOnly; Secure; SameSite=Lax",
            )
            .unwrap();
        assert!(!sanitized.contains("Domain="));
        assert!(sanitized.contains("Path=/"));
        assert!(sanitized.contains("Secure"));
        assert!(sanitized.contains("HttpOnly"));
        assert!(sanitized.contains("SameSite=Lax"));

        g.ingest_set_cookie("a", 1, "better-auth.csrf_token=xyz; Path=/");
        g.ingest_set_cookie("a", 1, "better-auth.session_token=tok; Path=/");

        let b_cookies = g.build_upstream_cookie_header("b", 1, "/", None).unwrap();
        assert!(b_cookies.contains("__Host-session=s1"));
        assert!(b_cookies.contains("better-auth.session_token=tok"));
        assert!(!b_cookies.contains("csrf_token"));
    }

    #[test]
    fn jar_view_matches_reference_merge_byte_for_byte() {
        let mut g = CookieGraph::new(false);
        g.ingest_set_cookie("a", 1, "session=root_tok; Path=/; HttpOnly");
        g.ingest_set_cookie("a", 1, "session=api_tok; Path=/api; HttpOnly");
        g.ingest_set_cookie("a", 1, "__Host-dt=dev123; Path=/; Secure");
        g.ingest_set_cookie("a", 1, "gone=; Path=/; Max-Age=0");
        g.ingest_set_cookie(
            "a",
            1,
            "old_exp=x; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        );
        g.ingest_set_cookie(
            "a",
            1,
            "future=ok; Path=/; Expires=Wed, 21 Oct 2037 07:28:00 GMT",
        );

        let view = g.build_jar_view("a", 1).expect("non-empty jar view");

        let huge_40 = (0..40)
            .map(|i| format!("c{i}=v{i}"))
            .collect::<Vec<_>>()
            .join("; ");
        let browser_cases = [
            None,
            Some(""),
            Some("   ; malformed ; "),
            Some("theme=dark; session=stale; gone=still_here"),
            Some("dup=1; session=old; dup=2; old_exp=stale; __Host-dt=old; extra=val%3D1"),
            Some("gone=1; old_exp=2"),
            Some(huge_40.as_str()),
        ];
        let paths = ["/", "/dashboard", "/api", "/api/users", "/apiv2"];

        for path in paths {
            for browser in browser_cases {
                let expected = g.build_upstream_cookie_header("a", 1, path, browser);
                let actual = view.merge_cookie_header(path, browser);
                assert_eq!(
                    actual, expected,
                    "parity mismatch for path={path:?}, browser={browser:?}"
                );
            }
        }
    }
}
