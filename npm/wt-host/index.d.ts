import type { ChildProcess, SpawnOptions } from "node:child_process";

export interface WorktreeSnapshot {
  name: string;
  repo: string;
  host: string;
  public_url: string;
  https_url: string | null;
  status: "sleeping" | "waking" | "running" | "external";
  virtual_port: number;
  real_port: number;
  port_map: [number, number][];
  spoof_localhost: boolean;
  idle_timeout_secs: number;
  pid: number | null;
  cwd: string | null;
  command: string[];
  cookie_peers: string[];
  active_connections: number;
  requests_total: number;
  last_activity_unix_ms: number;
}

export interface StatusResponse {
  repo: string;
  proxy_port: number;
  https_port: number | null;
  control_port: number;
  control_url: string;
  state_file: string | null;
  default_worktree: string | null;
  metrics: {
    requests_total: number;
    wakes_total: number;
    sleeps_total: number;
    oauth_callbacks_routed: number;
    websocket_upgrades: number;
  };
  worktrees: WorktreeSnapshot[];
  cookies: unknown;
  pending_oauth: unknown[];
}

export interface RegisterWorktreeSpec {
  name: string;
  repo?: string;
  cwd?: string;
  command: string[];
  virtual_port?: number;
  extra_virtual_ports?: number[];
  idle_timeout_secs?: number;
  spoof_localhost?: boolean;
  env?: Record<string, string>;
  start_now?: boolean;
}

export function binaryPath(): string;
export function status(controlUrl?: string): Promise<StatusResponse>;
export function registerWorktree(spec: RegisterWorktreeSpec, controlUrl?: string): Promise<WorktreeSnapshot>;
export function removeWorktree(worktree: string, controlUrl?: string): Promise<{ removed: boolean }>;
export function wakeWorktree(worktree: string, controlUrl?: string): Promise<WorktreeSnapshot>;
export function sleepWorktree(worktree: string, controlUrl?: string): Promise<{ slept: boolean; worktree: WorktreeSnapshot }>;
export function worktreeLogs(worktree: string, controlUrl?: string): Promise<{ worktree: string; lines: string[] }>;
export function cookieGroup(
  opts: { name: string; members: string[]; only?: string[]; exclude?: string[] },
  controlUrl?: string
): Promise<unknown>;
export function cookieLink(
  opts: {
    from: string;
    to: string;
    bidirectional?: boolean;
    transitive?: boolean;
    only?: string[];
    exclude?: string[];
  },
  controlUrl?: string
): Promise<unknown>;
export function cookieIsolate(controlUrl?: string): Promise<unknown>;
export function clearCookieJar(worktree: string, controlUrl?: string): Promise<{ cleared: string }>;
export function spawnWorktree(
  cmdArgs: string[],
  options?: {
    worktree?: string;
    repo?: string;
    virtualPort?: number;
    extraPorts?: number[];
    tls?: boolean;
    noAutoDaemon?: boolean;
    controlUrl?: string;
    cwd?: string;
    env?: NodeJS.ProcessEnv;
    stdio?: SpawnOptions["stdio"];
  }
): ChildProcess;
