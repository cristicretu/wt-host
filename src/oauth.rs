use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const OAUTH_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct PendingOAuthFlow {
    pub worktree: String,
    pub public_origin: String,
    pub callback_path: String,
    pub state: Option<String>,
    pub created_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingOAuthSummary {
    pub worktree: String,
    pub public_origin: String,
    pub callback_path: String,
    pub has_state: bool,
    pub age_secs: u64,
}

#[derive(Debug, Default)]
pub struct OAuthRouter {
    /// Exact OAuth `state` parameter -> flow (supports unlimited concurrent logins across worktrees!)
    by_state: HashMap<String, PendingOAuthFlow>,
    /// Callback path (e.g. `/api/auth/callback/google` or `/api/better-auth/callback/google`) -> most recent flow
    by_path: HashMap<String, PendingOAuthFlow>,
    /// Global fallback for callback paths when provider didn't include `redirect_uri` in Location query
    last_flow: Option<PendingOAuthFlow>,
}

impl OAuthRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn prune_expired(&mut self) {
        let now = Instant::now();
        self.by_state
            .retain(|_, f| now.duration_since(f.created_at) < OAUTH_TTL);
        self.by_path
            .retain(|_, f| now.duration_since(f.created_at) < OAUTH_TTL);
        if let Some(ref f) = self.last_flow {
            if now.duration_since(f.created_at) >= OAUTH_TTL {
                self.last_flow = None;
            }
        }
    }

    /// Inspect an outbound 3xx `Location` header returned by `worktree`.
    /// If it redirects to an external OAuth provider (or contains a `redirect_uri` pointing back
    /// to `http://localhost:<proxy_port>/...`), record the pending OAuth flow so the callback
    /// on bare `localhost:<proxy_port>` routes straight back to `worktree`.
    pub fn maybe_record_redirect(
        &mut self,
        worktree: &str,
        public_origin: &str,
        location: &str,
        proxy_port: u16,
    ) -> bool {
        let Some((scheme, rest)) = location.split_once("://") else {
            return false;
        };
        if scheme != "http" && scheme != "https" {
            return false;
        }
        let (host_port, path_and_query) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let host_only = host_port.split(':').next().unwrap_or("").to_ascii_lowercase();
        let is_local = host_only == "localhost"
            || host_only == "127.0.0.1"
            || host_only.ends_with(".localhost");

        let query = path_and_query.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params = parse_query_params(query);

        let redirect_uri = params
            .get("redirect_uri")
            .or_else(|| params.get("callback_url"))
            .or_else(|| params.get("callbackURL"));
        let state = params.get("state").cloned();

        let callback_path = redirect_uri
            .and_then(|uri| extract_local_callback_path(uri, proxy_port))
            .or_else(|| {
                // External OAuth authorize redirect even if redirect_uri is stored server-side
                if !is_local
                    && (path_and_query.contains("oauth")
                        || path_and_query.contains("authorize")
                        || host_only.contains("accounts.google.com")
                        || host_only.contains("github.com")
                        || host_only.contains("login.microsoftonline.com")
                        || host_only.contains("appleid.apple.com"))
                {
                    Some("/api/auth/callback".to_string())
                } else {
                    None
                }
            });

        let Some(callback_path) = callback_path else {
            return false;
        };

        self.prune_expired();
        let flow = PendingOAuthFlow {
            worktree: worktree.to_string(),
            public_origin: public_origin.to_string(),
            callback_path: callback_path.clone(),
            state: state.clone(),
            created_at: Instant::now(),
        };
        if let Some(st) = state {
            self.by_state.insert(st, flow.clone());
        }
        self.by_path.insert(callback_path, flow.clone());
        self.last_flow = Some(flow);
        true
    }

    /// Resolve an incoming request on bare `localhost:<proxy_port>` (e.g.
    /// `/api/auth/callback/google?code=123&state=XYZ` or `/api/better-auth/callback/google?...`).
    pub fn resolve_callback(&mut self, req_path: &str, req_query: Option<&str>) -> Option<PendingOAuthFlow> {
        self.prune_expired();

        // 1. Exact `state` match (race-free across parallel worktree logins)
        if let Some(q) = req_query {
            let params = parse_query_params(q);
            if let Some(st) = params.get("state") {
                if let Some(flow) = self.by_state.get(st) {
                    return Some(flow.clone());
                }
            }
        }

        // 2. Exact callback path match
        if let Some(flow) = self.by_path.get(req_path) {
            return Some(flow.clone());
        }

        // 3. Recognized OAuth callback path prefix match
        let lower = req_path.to_ascii_lowercase();
        let looks_like_callback = lower.contains("/callback")
            || lower.starts_with("/api/auth/")
            || lower.starts_with("/api/better-auth/")
            || lower.starts_with("/api/oauth/");
        if looks_like_callback {
            for (path, flow) in &self.by_path {
                if req_path.starts_with(path) || path.starts_with(req_path) {
                    return Some(flow.clone());
                }
            }
            if let Some(ref flow) = self.last_flow {
                return Some(flow.clone());
            }
        }

        None
    }

    pub fn summaries(&self) -> Vec<PendingOAuthSummary> {
        let now = Instant::now();
        self.by_path
            .values()
            .filter(|f| now.duration_since(f.created_at) < OAUTH_TTL)
            .map(|f| PendingOAuthSummary {
                worktree: f.worktree.clone(),
                public_origin: f.public_origin.clone(),
                callback_path: f.callback_path.clone(),
                has_state: f.state.is_some(),
                age_secs: now.duration_since(f.created_at).as_secs(),
            })
            .collect()
    }
}

fn extract_local_callback_path(uri: &str, proxy_port: u16) -> Option<String> {
    let (_, rest) = uri.split_once("://")?;
    let (host_port, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port_str) = match host_port.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host_port, None),
    };
    let h = host.to_ascii_lowercase();
    if h != "localhost" && h != "127.0.0.1" {
        return None;
    }
    if let Some(p) = port_str {
        if p.parse::<u16>().ok() != Some(proxy_port) {
            return None;
        }
    }
    let path = path_and_query.split('?').next().unwrap_or("/");
    Some(path.to_string())
}

pub fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_routes_concurrent_worktrees_by_state() {
        let mut r = OAuthRouter::new();
        assert!(r.maybe_record_redirect(
            "feat-a",
            "http://feat-a.anara.localhost:3000",
            "https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2Flocalhost%3A3000%2Fapi%2Fbetter-auth%2Fcallback%2Fgoogle&state=st_A",
            3000
        ));
        assert!(r.maybe_record_redirect(
            "feat-b",
            "http://feat-b.anara.localhost:3000",
            "https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2Flocalhost%3A3000%2Fapi%2Fbetter-auth%2Fcallback%2Fgoogle&state=st_B",
            3000
        ));

        let a = r
            .resolve_callback("/api/better-auth/callback/google", Some("code=1&state=st_A"))
            .unwrap();
        assert_eq!(a.worktree, "feat-a");

        let b = r
            .resolve_callback("/api/better-auth/callback/google", Some("code=2&state=st_B"))
            .unwrap();
        assert_eq!(b.worktree, "feat-b");
    }
}
