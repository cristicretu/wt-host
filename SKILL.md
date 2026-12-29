---
name: wt-host
description: Inspect, route, wake, and configure parallel git worktree dev servers and cookie-sharing topologies managed by wt-host.
---

# wt-host Agent Skill

Use `wt-host` when working inside a git worktree whose dev server runs behind the `wt-host` proxy.

## Environment Variables Injected Into Every Worktree

When launched via `wt-host run` or `wt-host register`, check these env vars first:

- `WT_HOST_URL`: Public URL for this worktree (e.g. `http://feat-auth.anara.localhost:3000`)
- `WT_HOST_WORKTREE`: Current worktree slug (e.g. `feat-auth`)
- `WT_HOST_COOKIE_PEERS`: Comma-separated worktrees sharing cookies with this worktree (empty = isolated)
- `WT_HOST_CONTROL_URL`: Local HTTP control API (default `http://127.0.0.1:47300`)
- `WT_HOST_VIRTUAL_PORT` / `WT_HOST_REAL_PORT`: Virtual port (`3000`) vs actual bound loopback port (`41001`)

## MCP Server (Preferred for Agents — 1 Shared Daemon for 50 Agents)

Connect to the single shared daemon at `http://127.0.0.1:47300/mcp` (Streamable HTTP MCP — zero per-agent subprocesses; stdio fallback: `wt-host mcp`) and call its native tools directly:

- `wt_status` / `wt_worktree_info`: inspect live URLs, port maps, cookie peers, and discovered `wt-host.toml`
- `wt_register` / `wt_remove` / `wt_wake` / `wt_sleep` / `wt_logs`: manage lazy dev servers and inspect stdout/stderr
- `wt_cookie_group` / `wt_cookie_link` / `wt_cookie_isolate`: mutate the live cookie-sharing graph

## Inspect Live Topology

```bash
wt-host status --json
wt-host doctor --json
# or directly over HTTP from inside any script/browser tool:
curl -s http://localhost:3000/__wt/status
```

## Run a Worktree Dev Server (Hardcoded `localhost:3000`, Zero Port Collisions)

```bash
# Auto-detects current git branch & repo, and auto-starts daemon if needed
wt-host run -- pnpm dev

# Multi-port (e.g. Anara web on :3000 + TanStack devtools on :42069)
wt-host run --map 42069 -- pnpm dev

# Explicit worktree override or HTTPS/HTTP2 enabled on auto-start
wt-host run --worktree feat-auth --tls --map 42069 -- pnpm dev

# Quick daily commands
wt-host ls
wt-host open
wt-host open --https
wt-host tls trust
```

Inside the process tree, `bind(3000)` and loopback `connect(3000)` are transparently virtualized to the worktree's private port. `fetch("http://localhost:3000/...")` always hits the current worktree, never another worktree.

## Configure Cookie-Sharing Topologies at Runtime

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
