# wt-host

Local dev server router, transparent `localhost:3000` socket virtualization engine, and programmable cookie-sharing graph for parallel git worktrees.

Run 50 worktrees whose apps all hardcode `http://localhost:3000` (OAuth redirect URIs, Better Auth `baseURL`/`trustedOrigins`, SSR self-fetches, WebSocket HMR, secondary devtools ports) with zero `EADDRINUSE`, zero `sudo`, and zero `/etc/hosts` edits.

## Architecture

`wt-host` combines two layers in a single self-contained binary (embedding `libwt_shim.{dylib,so}` and `wt-trampoline`):

1. **OS Socket Virtualization (`shim/wt_shim.c` + `shim/wt_trampoline.c`)**
   - Injected via `DYLD_INSERT_LIBRARIES` (macOS `__DATA,__interpose`) or `LD_PRELOAD` (Linux `dlsym(RTLD_NEXT)`).
   - Intercepts `bind()`, `connect()`, `connectx()` (macOS), `getsockname()`, `getpeername()`, `close()`, `dup()`, and `dup2()` across IPv4 (`127.0.0.0/8`, `0.0.0.0`) and IPv6 (`::1`, `::`, `::ffff:127.x.x.x`).
   - Rewrites `bind(:3000)` to a worktree-private port (e.g. `:41001`) while `getsockname()` continues reporting `:3000` to the app.
   - Rewrites loopback `connect(:3000)` inside that worktree's process tree to `:41001`, so SSR calls like `fetch("http://localhost:3000/api/...")` stay isolated inside their own worktree.
   - Preserves interposition across macOS SIP-protected shells (`/bin/sh`, `/usr/bin/env`) via `wt-trampoline`, a non-SIP PATH wrapper that restores `DYLD_INSERT_LIBRARIES` from `WT_SHIM_DYLIB` before `execv`ing `node`, `bun`, `python3`, etc.
   - Supports multi-port virtualization via `WT_PORT_MAP="3000=41001,42069=41002"` (e.g. Vite `:3000` + TanStack devtools `:42069`).

2. **Reverse Proxy, OAuth Callback Router, and Cookie-Sharing Graph (`src/`)**
   - Listens on `127.0.0.1:3000` and `[::1]:3000`, routing `<branch>.<repo>.localhost:3000` (RFC 6761 native browser resolution) to each worktree's private port.
   - Rewrites `Host`, `Origin`, `Referer`, `X-Forwarded-Host`, `X-Forwarded-Proto`, `Location`, and `Access-Control-Allow-Origin`, and proxies WebSocket upgrades bidirectionally (`hyper::upgrade` + `copy_bidirectional`).
   - **OAuth callback router:** Detects outbound 3xx redirects whose `redirect_uri` targets `http://localhost:3000/...` (matching Better Auth `/api/better-auth/callback/*`, NextAuth `/api/auth/callback/*`, etc.), indexes active flows by `state` (safe under concurrent logins across worktrees) and callback path, routes the bare `http://localhost:3000/...` callback straight to the initiating worktree with that worktree's server-side state cookie injected, syncs the resulting session cookies, and redirects back to `http://<branch>.<repo>.localhost:3000/...`.
   - **Authoritative Cookie Graph:** Strips `Domain=` from backend `Set-Cookie` headers so browser cookies stay host-only (`__Host-` safe, zero accidental subdomain bleed), stores per-worktree jars with monotonic Lamport versioning, propagates writes and `Max-Age=0` deletions across configured graph edges, merges jars into upstream `Cookie` headers, and emits `Set-Cookie` headers to keep browser DevTools and `document.cookie` synchronized.
   - **Lazy wake & auto-sleep:** Managed worktrees start sleeping (`0` RAM/CPU), wake once under a single-flight lock while holding incoming HTTP/WS requests until the port accepts connections, and terminate their process group (`killpg`) after `idle_timeout_secs`.

## Build

```bash
cargo build --release
# Binary is at ./target/release/wt-host (self-contained with embedded shim + trampoline)
```

## Quick Start

Zero-config daily usage inside any git worktree (auto-detects repo & branch from `.git`, truncating >63-char branch names to valid RFC 1035 DNS labels, and auto-starts the background daemon if not running):

```bash
# Terminal 1 (inside worktree A)
wt-host run --map 42069 -- pnpm dev
# -> http://<branch-a>.anara.localhost:3000

# Terminal 2 (inside worktree B)
wt-host run --map 42069 -- pnpm dev
# -> http://<branch-b>.anara.localhost:3000

# Inspect active routes or open current worktree in browser
wt-host ls
wt-host open
```

### Local HTTPS + HTTP/2 (Optional)

Enable local TLS with ALPN HTTP/2 and dynamic SNI leaf certs signed by a persistent local Root CA (`~/.wt-host/certs/`):

```bash
# Trust the local Root CA in your macOS login keychain (no sudo required)
wt-host tls trust

# Start daemon with both HTTP (:3000) and HTTPS/HTTP2 (:3443)
wt-host daemon --repo anara --port 3000 --tls
# Or with custom HTTPS port:
wt-host daemon --repo anara --port 3000 --https-port 8443

# Open the HTTPS URL for the current worktree
wt-host open --https
```

### Persistent State & Lazy Worktrees

Cookie graph rules, live session jars, and managed worktree registrations automatically persist to `~/.wt-host/state.json` (mode `0600`) across daemon restarts (pass `--no-persist` to disable).

Register lazy wake-on-request worktrees (or declare them in `wt-host.toml`, see [wt-host.example.toml](wt-host.example.toml)):

```bash
wt-host register --worktree feat-old \
  --cwd /path/to/repo/.worktrees/feat-old/apps/web \
  --map 42069 \
  --idle-timeout 300 \
  -- pnpm dev
```

## Cookie-Sharing Graph

All topologies can be configured statically in `wt-host.toml` or mutated live via CLI / HTTP control API (`http://127.0.0.1:47300`):

```bash
# Default: all worktrees isolated
wt-host cookie isolate

# Pairwise symmetric clusters: A<->B share, C<->D share
wt-host cookie group pair-ab feat-a feat-b
wt-host cookie group pair-cd feat-c feat-d

# Non-transitive chain: A<->C and C<->D
#   A -> C (not D), C -> A & D, D -> C (not A)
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

## Anara / Vite / Next.js + Better Auth Notes

Patterns verified against real monorepo auth configurations (TanStack Start / Vite / Next.js + Better Auth):

- **Aligned `X-Forwarded-Host` and `Origin`:** Dev-auth and origin guards often derive the request origin from `x-forwarded-host` + `x-forwarded-proto` before falling back to `request.url`. With `spoof_localhost = true` (default), `wt-host` aligns `Host`, `Origin`, `Referer`, `X-Forwarded-Host`, and `X-Forwarded-Proto` to `http://localhost:<virtual_port>` so strict origin checks pass.
- **Secondary dev ports:** Configs like `devtoolsPort = 42069 + (serverPort - 3000)` collide whenever multiple worktrees think `PORT=3000`. Pass `--map 42069` (or `extra_virtual_ports = [42069]`) to virtualize secondary ports per worktree.
- **Better Auth OAuth callbacks & `__Secure-` / `__Host-` cookies:** Better Auth sets `__Secure-better-auth.state` on the worktree subdomain before redirecting to Google/GitHub with `redirect_uri=http://localhost:3000/api/better-auth/callback/google`. Because `wt-host` holds the worktree's authoritative cookie jar, it injects that state cookie when the callback hits bare `localhost:3000`, keeping CSRF state checks enabled without app changes.
- **Subdomain cookie leakage:** Cross-subdomain cookie configs (`Domain=.anara.local.anara.localhost`) force all subdomains to share sessions. `wt-host` strips `Domain=` from browser `Set-Cookie` headers and enforces sharing strictly via the Cookie Graph.

## Agent Introspection

Every child process receives:

- `WT_HOST_URL` (`http://feat-auth.anara.localhost:3000`)
- `WT_HOST_WORKTREE` (`feat-auth`)
- `WT_HOST_COOKIE_PEERS` (comma-separated peers sharing cookies with this worktree)
- `WT_HOST_CONTROL_URL` (`http://127.0.0.1:47300`)
- `WT_HOST_VIRTUAL_PORT` / `WT_HOST_REAL_PORT`

Live state is available via CLI or HTTP:

```bash
wt-host status --json
curl -s http://localhost:3000/__wt/status
```

See [SKILL.md](SKILL.md) for the agent skill reference.

## Verification & Latency Benchmark

Run unit tests and end-to-end multi-process proof tests (6 concurrent Node.js + Bun servers hardcoding `:3000`, SSR self-fetch isolation, WebSocket upgrade echo, concurrent OAuth callbacks, all 4 cookie graph topologies, lazy wake + auto-sleep, CLI binary):

```bash
cargo test --release
```

Run the interleaved A/B latency overhead benchmark (7 alternating rounds x 500 keep-alive requests per path), the 50-worktree real Node.js benchmark (`bench/true_eval.mjs`), or the unmasked pure-Rust proxy ceiling benchmark (`examples/proxy_bench.rs`):

```bash
node tests/scripts/bench_latency.mjs
node bench/true_eval.mjs
WT_HOST_BIN=./target/release/wt-host cargo run --release --example proxy_bench
```

Measured on `darwin arm64` (Apple M4 Max, Node `v24.9.0`, release build):

- **50-worktree logged-in Node.js workload (`bench/true_eval.mjs`, 10-cookie header + Host/Origin/Referer rewrite, N=5 interleaved A/B):**
  - Sequential proxy overhead p50: `0.0405 ms -> 0.0319 ms` (`-21.2%`), total p50 `0.0924 ms -> 0.0801 ms`, p95 `0.1408 ms -> 0.1279 ms`.
- **Unmasked 32-worker pure-Rust proxy throughput (`examples/proxy_bench.rs`, 50 worktrees, 10-cookie jar merge, 64,000 reqs/run, N=5 interleaved A/B):**
  - `62,772 RPS -> 65,789 RPS` (`+4.8%`, p95 `0.5866 ms -> 0.5490 ms`), reaching `98.2%` of the theoretical 2-hop loopback HTTP/1.1 ceiling (`133,980 / 2 = 66,990 RPS`).
