<img src=".github/header.webp" alt="wt-host. Every branch gets localhost:3000." width="100%">

# wt-host

Local dev server router, transparent `localhost:3000` socket virtualization engine, local HTTPS/HTTP2 proxy, single-daemon MCP server, and programmable cookie-sharing graph for parallel git worktrees.

Run 50 worktrees whose apps all hardcode `http://localhost:3000` (OAuth redirect URIs, Better Auth / NextAuth `baseURL`/`trustedOrigins`, SSR self-fetches, WebSocket HMR, secondary devtools ports) with zero `EADDRINUSE`, zero `sudo`, and zero `/etc/hosts` edits.

## 30-Second Start

No Rust toolchain required. Works on macOS (`arm64`, `x64`) and Linux (`x64`, `arm64`).

```bash
# 1. One-time machine setup: trusts local HTTPS CA (no sudo on macOS), starts background
#    daemon on login (LaunchAgent / systemd), installs agent SKILL.md, and wires MCP
npx wt-host setup

# 2. Optional: generate wt-host.toml at your repo root (auto-detects repo & ports)
npx wt-host init

# 3. Inside any git worktree, run your dev server (zero args auto-runs package.json `dev`):
npx wt-host
# or pass any command explicitly:
npx wt-host run -- pnpm dev
# -> http://<branch>.myapp.localhost:3000 | https://<branch>.myapp.localhost:3443
```

Or add it once to your repo so teammates get it automatically with `pnpm install`:

```bash
pnpm add -D wt-host
```

Alternative installs:

```bash
# Direct binary (macOS / Linux)
curl -fsSL https://raw.githubusercontent.com/cristicretu/wt-host/main/scripts/install.sh | sh

# From source (Rust)
cargo install --path .
```

Check machine and workspace health, grab URLs, alias external ports, or wait for readiness:

```bash
wt-host doctor
wt-host ls
wt-host get --https
wt-host alias api 8080
wt-host wait --path / --status 200
wt-host open --https
```

## Architecture

`wt-host` ships as one self-contained native binary (embedding `libwt_shim.{dylib,so}`, `wt-trampoline`, `wt_node_guard.cjs`, and `SKILL.md`):

1. **OS Socket Virtualization (`shim/wt_shim.c`, `shim/wt_trampoline.c`, `shim/wt_node_guard.cjs`)**
   - Injected via `DYLD_INSERT_LIBRARIES` (macOS `__DATA,__interpose`) or `LD_PRELOAD` (Linux `dlsym(RTLD_NEXT)`).
   - Intercepts `bind()`, `connect()`, `connectx()` (macOS), `getsockname()`, `getpeername()`, `close()`, `dup()`, and `dup2()` across IPv4 and IPv6 loopback.
   - Rewrites `bind(:3000)` to a worktree-private port (e.g. `:41001`) while `getsockname()` continues reporting `:3000` to the app.
   - Rewrites loopback `connect(:3000)` inside that worktree's process tree to `:41001`, so SSR calls like `fetch("http://localhost:3000/api/...")` stay isolated inside their own worktree.
   - Preserves interposition across macOS SIP-protected shells (`/bin/sh`, `/usr/bin/env`) via `wt-trampoline` (PATH wrapper) and `wt_node_guard.cjs` (`NODE_OPTIONS` fallback for absolute-path `node` invocations).
   - Supports multi-port virtualization via `WT_PORT_MAP="3000=41001,42069=41002"` (e.g. Vite `:3000` + TanStack devtools `:42069`).
   - Automatically sets `NODE_EXTRA_CA_CERTS` (merging with any existing CA bundle) so Node SSR `fetch("https://...")` trusts the local CA, and `__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS` so Vite 6-8 accepts `.localhost` / custom `--tld` hosts without config edits.

2. **HTTP/1.1 + HTTPS/HTTP2 Reverse Proxy & OAuth Callback Router (`src/proxy.rs`, `src/tls.rs`, `src/oauth.rs`)**
   - Listens on `127.0.0.1:3000` + `[::1]:3000` (HTTP) and optionally `:3443` (HTTPS with ALPN `h2` + dynamic SNI leaf certs signed by `~/.wt-host/certs/ca-cert.pem`).
   - Routes `<branch>.<repo>.localhost` (RFC 6761 native browser resolution, zero `/etc/hosts` edits) — or any custom `--tld` (e.g. `--tld local.company.dev` for Sign in with Apple) — to each worktree's private IPv4 or IPv6 loopback port.
   - Aligns `Host`, `Origin`, `Referer`, `X-Forwarded-Host`, and `X-Forwarded-Proto`, prevents self-proxy loops (`X-WT-Host-Hops` -> `508 Loop Detected`), rewrites `Location` and `Access-Control-Allow-Origin`, renders an interactive dark/light route directory with search and path/query carry-over on unknown hosts, and proxies WebSocket upgrades (`ws://` / `wss://` HMR) bidirectionally.
   - **OAuth callback router:** Captures outbound 3xx redirects whose `redirect_uri` targets `http://localhost:3000/...` (Better Auth `/api/better-auth/callback/*`, NextAuth `/api/auth/callback/*`, etc.), returns a `307` from bare `localhost:3000` to the initiating worktree with the callback path and query intact, then proxies the callback with that browser’s cookies.

3. **Authoritative Cookie-Sharing Graph (`src/cookie_graph.rs`)**
   - Strips `Domain=` from backend `Set-Cookie` headers so browser cookies stay strictly host-only (`__Host-` compliant, zero accidental subdomain bleed).
   - Maintains a separate jar for each browser profile and worktree with monotonic Lamport versioning, propagates writes and `Max-Age=0` deletions across configured graph edges, merges jars into upstream `Cookie` headers, and emits `Set-Cookie` headers to keep browser DevTools and `document.cookie` synchronized.
   - Persists graph rules, live session jars, and managed worktrees to `~/.wt-host/state.json` (mode `0600`) across daemon restarts.

4. **Lazy Wake & Auto-Sleep (`src/state.rs`)**
   - Managed worktrees start sleeping (`0` RAM/CPU), wake once under a single-flight lock while holding incoming HTTP/WS requests until the port accepts connections, and terminate their process group (`killpg`) after `idle_timeout_secs`.

## Cookie-Sharing Graph

Each browser profile can sign in as a different user on the same worktree. Links and groups share updates and logouts **within one profile**. Use the full `<branch>.<repo>.<tld>` URLs under the same repo domain for sharing. Short aliases and bare localhost use host-only profiles.

When the backend sets a cookie, the proxy also issues a random `wt_host_browser` HttpOnly session cookie scoped to `<repo>.<tld>`. Only the proxy uses it. Application cookies remain host-only. Scripted clients must retain the proxy cookie to use the graph. A request without it only sends its own cookies upstream.

Daemon restarts preserve jars for browsers that still have their profile cookie. On upgrade, wt-host keeps graph rules and managed worktrees but ignores old jars with no browser owner. You may need to sign in again.

Configure statically in `wt-host.toml` or mutate live via CLI, HTTP control API, or MCP:

```bash
# Default: all worktrees isolated
wt-host cookie isolate

# Pairwise symmetric clusters: A<->B share, C<->D share
wt-host cookie group pair-ab feat-a feat-b
wt-host cookie group pair-cd feat-c feat-d

# Non-transitive chain: A<->C and C<->D (A reaches C, not D; C reaches A and D)
wt-host cookie link feat-a feat-c --both --non-transitive
wt-host cookie link feat-c feat-d --both --non-transitive

# Transitive chain: A<->C and C<->D form one shared ring (A <-> C <-> D)
wt-host cookie link feat-a feat-c --both --transitive
wt-host cookie link feat-c feat-d --both --transitive

# Share only auth session cookies while isolating CSRF and OAuth state cookies
wt-host cookie link feat-a feat-b --both \
  --only "better-auth.*,__Secure-better-auth.*,__Host-*" \
  --exclude "*csrf*,*state*"
```

## Repo Config (`wt-host.toml`)

Commit a minimal `wt-host.toml` at your repo root (or generate one with `wt-host init`):

```toml
repo = "myapp"
proxy_port = 3000
https_port = 3443
default_virtual_port = 3000
extra_virtual_ports = [42069]
```

`wt-host run` walks upward from any subdirectory (e.g. `apps/web/`) to pick up `wt-host.toml` automatically. See [wt-host.example.toml](wt-host.example.toml) for cookie groups and lazy-wake worktree examples.

## AI Agent Integration (1 Shared Daemon for 50 Agents)

- **Shared Streamable HTTP MCP (`http://127.0.0.1:47300/mcp`):** One `wt-host daemon` process serves all 50 agents concurrently (zero per-agent MCP subprocesses, JSON-RPC batch support, 11 native tools including `wt_wait_ready`, plus Skills over MCP via `resources/list` + `resources/read` at `skill://wt-host/SKILL.md`). `wt-host setup` auto-wires Claude Code and Cursor when installed; for any other MCP client:

```json
{
  "mcpServers": {
    "wt-host": {
      "type": "http",
      "url": "http://127.0.0.1:47300/mcp"
    }
  }
}
```

  Stdio fallback for stdio-only clients: `"command": "wt-host", "args": ["mcp"]`.

- **Agent Skill:** `wt-host setup` installs [SKILL.md](SKILL.md) into `~/.agents/skills/wt-host/`, `~/.claude/skills/wt-host/`, and `~/.codex/skills/wt-host/`.
- **Injected Env Vars:** Every child process receives `WT_HOST_URL`, `WT_HOST_WORKTREE`, `WT_HOST_COOKIE_PEERS`, `WT_HOST_CONTROL_URL`, `WT_HOST_VIRTUAL_PORT`, and `WT_HOST_REAL_PORT`.
- **Node / TypeScript SDK:**

```ts
import { status, cookieLink, registerWorktree, spawnWorktree } from "wt-host";

await cookieLink({ from: "feat-a", to: "feat-b", bidirectional: true });
const state = await status();
```

## Benchmarks & Verification

Run all unit, parity, and multi-process E2E tests (Node + Bun `:3000` virtualization, SSR isolation, WebSocket HMR, OAuth callbacks, all 4 cookie graph topologies, HTTPS/HTTP2 SNI, persistence, SIP node guard, and MCP):

```bash
cargo test --release
```

Measured on `darwin arm64` (Apple M4 Max, Node `v24.9.0`, release build, 50 registered worktrees, `N = 5` interleaved A/B):

- **HTTP proxy (10-cookie logged-in requests):** `0.032 ms` p50 overhead; `65,789 RPS` unmasked across 32 workers (`98.2%` of the 2-hop loopback HTTP/1.1 ceiling).
- **Shared HTTP MCP (`POST /mcp`):** `31,212 RPS` across 50 concurrent agents on 1 daemon (`wt_status` `0.11 ms` p50, `wt_worktree_info` `0.12 ms` p50).

See [RELEASING.md](RELEASING.md) for npm and GitHub Release publishing steps.

## Curly Stack

wt-host is one of the five small dev tools in [Curly Stack](https://stack.cretu.dev). These are the others:

<a href="https://github.com/cristicretu/gh-mount"><img src="https://raw.githubusercontent.com/cristicretu/gh-mount/main/.github/figure.webp" alt="gh-mount" width="150"></a>
<a href="https://github.com/cristicretu/npm-mount"><img src="https://raw.githubusercontent.com/cristicretu/npm-mount/main/.github/figure.webp" alt="npm-mount" width="150"></a>
<a href="https://github.com/cristicretu/tab-fs"><img src="https://raw.githubusercontent.com/cristicretu/tab-fs/main/.github/figure.webp" alt="tab-fs" width="150"></a>
<a href="https://github.com/cristicretu/p2p-localhost"><img src="https://raw.githubusercontent.com/cristicretu/p2p-localhost/main/.github/figure.webp" alt="p2p-localhost" width="150"></a>

To install all five:

```bash
curl -fsSL https://stack.cretu.dev/install.sh | sh
```

## License

[MIT](LICENSE)
