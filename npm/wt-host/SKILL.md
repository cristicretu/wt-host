---
name: wt-host
description: Inspect, route, wake, wait for readiness, and configure parallel git worktree dev servers and cookie-sharing topologies managed by wt-host.
---

# wt-host Agent Skill

Use `wt-host` when working inside a git worktree whose dev server runs behind the `wt-host` proxy.

## Environment Variables Injected Into Every Worktree

When launched via `wt-host` / `wt-host run` / `wt-host register`, check these env vars first:

- `WT_HOST_URL`: Public URL for this worktree (e.g. `http://feat-auth.myapp.localhost:3000`)
- `WT_HOST_WORKTREE`: Current worktree slug (e.g. `feat-auth`)
- `WT_HOST_COOKIE_PEERS`: Comma-separated worktrees sharing cookies with this worktree (empty = isolated)
- `WT_HOST_CONTROL_URL`: Local HTTP control API (default `http://127.0.0.1:47300`)
- `WT_HOST_VIRTUAL_PORT` / `WT_HOST_REAL_PORT`: Virtual port (`3000`) vs actual bound loopback port (`41001`)
- `NODE_EXTRA_CA_CERTS`: Automatically points to the `wt-host` Local Dev CA (merged with any existing CA bundle) so Node SSR `fetch("https://...")` trusts local HTTPS worktrees automatically
- `__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS`: Automatically includes `.localhost` (and any custom `--tld`) so Vite 6-8 accepts worktree hostnames without editing `vite.config.ts`

## MCP Server (Preferred for Agents — 1 Shared Daemon for 50 Agents)

Connect to the single shared daemon at `http://127.0.0.1:47300/mcp` (Streamable HTTP MCP — zero per-agent subprocesses; stdio fallback: `wt-host mcp`).

Tools:
- `wt_status` / `wt_worktree_info`: inspect live URLs, port maps, cookie peers, and discovered `wt-host.toml`
- `wt_wait_ready`: wait until a worktree is registered, accepting TCP connections, and optionally returning a healthy HTTP status (eliminates blind `sleep` loops)
- `wt_register` / `wt_remove` / `wt_wake` / `wt_sleep` / `wt_logs`: manage lazy dev servers and inspect stdout/stderr
- `wt_cookie_group` / `wt_cookie_link` / `wt_cookie_isolate`: mutate the live cookie-sharing graph

Resources (Skills over MCP):
- `resources/list` + `resources/read` (`skill://wt-host/SKILL.md`) exposes this skill directly from the MCP server.

## Inspect Live Topology & Wait for Readiness

```bash
wt-host status --json
wt-host doctor --json
wt-host get                            # prints only the current worktree's URL
wt-host get feat-auth --https          # prints only the HTTPS URL
wt-host wait feat-auth --path / --status 200 --timeout-ms 30000
# or directly over HTTP from inside any script/browser tool:
curl -s http://localhost:3000/__wt/status
```

## Run or Alias Dev Servers (Hardcoded `localhost:3000`, Zero Port Collisions)

```bash
# Zero-arg: auto-detects package.json `scripts.dev` + lockfile package manager (pnpm/bun/yarn/npm)
wt-host

# Explicit command (auto-detects git branch & repo, auto-starts daemon if needed)
wt-host run -- pnpm dev

# Multi-port (e.g. Vite web on :3000 + TanStack devtools on :42069)
wt-host run --map 42069 -- pnpm dev

# Alias an already-running local port (Docker Compose, Postgres UI, Storybook)
wt-host alias api 8080

# Custom TLD for strict OAuth providers like Sign in with Apple
wt-host daemon --tls --tld local.yourcompany.dev

# Quick daily commands
wt-host ls
wt-host open
wt-host open --https
wt-host tls trust
```

Inside the process tree, `bind(3000)` and loopback `connect(3000)` are transparently virtualized to the worktree's private port. `fetch("http://localhost:3000/...")` always hits the current worktree, never another worktree.

## Configure Cookie-Sharing Topologies at Runtime

Sharing applies within a browser profile. Use full worktree URLs under the same repo domain and retain the HttpOnly `wt_host_browser` cookie across requests. For multi-user QA, use separate browser profiles or cookie stores.

```bash
# All worktrees isolated (default)
wt-host cookie isolate

# Pairwise clusters: A<->B and C<->D
wt-host cookie group pair-ab feat-a feat-b
wt-host cookie group pair-cd feat-c feat-d

# Non-transitive chain: A<->C and C<->D (A does NOT reach D)
wt-host cookie link feat-a feat-c --both --non-transitive
wt-host cookie link feat-c feat-d --both --non-transitive

# Transitive chain: A<->C and C<->D (A reaches D through C)
wt-host cookie link feat-a feat-c --both --transitive
wt-host cookie link feat-c feat-d --both --transitive

# Share only auth session cookies while keeping CSRF cookies isolated
wt-host cookie link feat-a feat-b --both \
  --only "better-auth.*,__Secure-better-auth.*,__Host-*" \
  --exclude "*csrf*,*state*"
```

## Manage Lazy Worktrees & Logs

```bash
wt-host register --worktree feat-old --cwd /path/to/wt --idle-timeout 300 -- pnpm dev
wt-host wake feat-old
wt-host sleep feat-old
wt-host logs feat-old
```
