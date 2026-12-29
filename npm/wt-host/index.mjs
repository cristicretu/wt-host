import { spawn } from "node:child_process";
import { resolveBinaryPath } from "./bin/wt-host.js";

const DEFAULT_CONTROL_URL =
  process.env.WT_HOST_CONTROL_URL || "http://127.0.0.1:47300";

export function binaryPath() {
  return resolveBinaryPath();
}

async function ctrlFetch(method, pathname, body, controlUrl = DEFAULT_CONTROL_URL) {
  const base = controlUrl.replace(/\/+$/, "");
  const res = await fetch(`${base}${pathname}`, {
    method,
    headers: body !== undefined ? { "content-type": "application/json" } : undefined,
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  const text = await res.text();
  let json;
  try {
    json = JSON.parse(text);
  } catch {
    json = { raw: text };
  }
  if (!res.ok) {
    throw new Error(`wt-host HTTP ${res.status}: ${json.error || text}`);
  }
  return json;
}

export function status(controlUrl) {
  return ctrlFetch("GET", "/api/status", undefined, controlUrl);
}

export function registerWorktree(spec, controlUrl) {
  return ctrlFetch("POST", "/api/worktrees", spec, controlUrl);
}

export function removeWorktree(worktree, controlUrl) {
  return ctrlFetch("DELETE", `/api/worktrees/${encodeURIComponent(worktree)}`, undefined, controlUrl);
}

export function wakeWorktree(worktree, controlUrl) {
  return ctrlFetch("POST", `/api/worktrees/${encodeURIComponent(worktree)}/wake`, undefined, controlUrl);
}

export function waitReady(worktree, opts = {}, controlUrl) {
  return ctrlFetch(
    "POST",
    `/api/worktrees/${encodeURIComponent(worktree)}/wait`,
    opts,
    controlUrl
  );
}

export function aliasPort(name, port, opts = {}, controlUrl) {
  return ctrlFetch(
    "POST",
    "/api/worktrees",
    {
      name,
      repo: opts.repo,
      command: [],
      virtual_port: port,
      real_port: port,
      spoof_localhost: opts.spoofLocalhost,
    },
    controlUrl
  );
}

export function sleepWorktree(worktree, controlUrl) {
  return ctrlFetch("POST", `/api/worktrees/${encodeURIComponent(worktree)}/sleep`, undefined, controlUrl);
}

export function worktreeLogs(worktree, controlUrl) {
  return ctrlFetch("GET", `/api/logs/${encodeURIComponent(worktree)}`, undefined, controlUrl);
}

export function cookieGroup(opts, controlUrl) {
  return ctrlFetch("POST", "/api/cookies/group", opts, controlUrl);
}

export function cookieLink(opts, controlUrl) {
  return ctrlFetch(
    "POST",
    "/api/cookies/link",
    { bidirectional: true, ...opts },
    controlUrl
  );
}

export function cookieIsolate(controlUrl) {
  return ctrlFetch("POST", "/api/cookies/mode", { isolated: true }, controlUrl);
}

export function clearCookieJar(worktree, controlUrl) {
  return ctrlFetch("DELETE", `/api/cookies/jar/${encodeURIComponent(worktree)}`, undefined, controlUrl);
}

export function spawnWorktree(cmdArgs, options = {}) {
  const args = [];
  if (options.controlUrl) args.push("--control", options.controlUrl);
  args.push("run");
  if (options.worktree) args.push("--worktree", options.worktree);
  if (options.repo) args.push("--repo", options.repo);
  if (options.virtualPort) args.push("--virtual-port", String(options.virtualPort));
  if (options.extraPorts) {
    for (const p of options.extraPorts) args.push("--map", String(p));
  }
  if (options.tls) args.push("--tls");
  if (options.noAutoDaemon) args.push("--no-auto-daemon");
  args.push("--", ...cmdArgs);

  return spawn(binaryPath(), args, {
    cwd: options.cwd,
    env: options.env || process.env,
    stdio: options.stdio || "inherit",
  });
}
