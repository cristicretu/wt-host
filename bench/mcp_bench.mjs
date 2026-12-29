import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");
const BIN = process.env.WT_HOST_BIN || path.join(ROOT, "target/release/wt-host");

function percentile(sorted, p) {
  const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
  return sorted[idx];
}

async function waitHealth(ctrlUrl, ms = 10_000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    try {
      const r = await fetch(`${ctrlUrl}/api/health`);
      if (r.ok) return;
    } catch {}
    await new Promise((r) => setTimeout(r, 25));
  }
  throw new Error(`health timeout on ${ctrlUrl}`);
}

function httpPostMcp(agent, port, payloadStr) {
  return new Promise((resolve, reject) => {
    const t0 = process.hrtime.bigint();
    const req = http.request(
      {
        hostname: "127.0.0.1",
        port,
        path: "/mcp",
        method: "POST",
        agent,
        headers: {
          "content-type": "application/json",
          accept: "application/json, text/event-stream",
          "content-length": Buffer.byteLength(payloadStr),
        },
      },
      (res) => {
        let body = "";
        res.on("data", (c) => (body += c));
        res.on("end", () => {
          const dtMs = Number(process.hrtime.bigint() - t0) / 1e6;
          if (res.statusCode !== 200) {
            reject(new Error(`HTTP ${res.statusCode}: ${body.slice(0, 120)}`));
          } else {
            resolve({ dtMs, body });
          }
        });
      }
    );
    req.on("error", reject);
    req.write(payloadStr);
    req.end();
  });
}

async function main() {
  const offset = Number(process.env.BENCH_PORT_OFFSET || 0);
  const proxyPort = 48600 + offset;
  const ctrlPort = 48601 + offset;
  const ctrlUrl = `http://127.0.0.1:${ctrlPort}`;

  const daemon = spawn(
    BIN,
    [
      "daemon",
      "--repo",
      "anara",
      "--port",
      String(proxyPort),
      "--control-port",
      String(ctrlPort),
      "--port-range-start",
      String(48700 + offset),
      "--no-persist",
    ],
    { stdio: ["ignore", "pipe", "pipe"] }
  );

  const procs = [daemon];
  const cleanup = () => {
    for (const p of procs.reverse()) {
      try {
        p.kill("SIGTERM");
      } catch {}
    }
  };

  try {
    await waitHealth(ctrlUrl);

    // Register 50 worktrees to match real 50-agent scale
    for (let i = 0; i < 50; i++) {
      const r = await fetch(`${ctrlUrl}/api/worktrees`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          name: `wt-${String(i).padStart(2, "0")}`,
          repo: "anara",
          virtual_port: 3000,
        }),
      });
      if (!r.ok) throw new Error(`register failed: ${r.status}`);
    }

    // --- 1. Benchmark stdio MCP (`wt-host mcp`) ---
    const mcp = spawn(BIN, ["--control", ctrlUrl, "mcp"], {
      stdio: ["pipe", "pipe", "ignore"],
    });
    procs.push(mcp);

    const rl = readline.createInterface({ input: mcp.stdout });
    const pending = new Map();
    rl.on("line", (line) => {
      if (!line.trim()) return;
      const msg = JSON.parse(line);
      const entry = pending.get(msg.id);
      if (entry) {
        pending.delete(msg.id);
        entry.resolve(msg);
      }
    });

    let nextId = 1;
    function stdioCall(method, params = {}) {
      return new Promise((resolve, reject) => {
        const id = nextId++;
        const t0 = process.hrtime.bigint();
        pending.set(id, {
          resolve: (msg) => {
            const dtMs = Number(process.hrtime.bigint() - t0) / 1e6;
            resolve({ dtMs, msg });
          },
          reject,
        });
        mcp.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
      });
    }

    // Initialize + warmup
    const initRes = await stdioCall("initialize", {});
    if (initRes.msg?.result?.serverInfo?.name !== "wt-host") {
      throw new Error("init failed: " + JSON.stringify(initRes));
    }
    for (let i = 0; i < 20; i++) {
      await stdioCall("tools/list", {});
      await stdioCall("tools/call", { name: "wt_status", arguments: {} });
    }

    // Measure stdio tools/list (500 calls)
    const listTimes = [];
    for (let i = 0; i < 500; i++) {
      const { dtMs, msg } = await stdioCall("tools/list", {});
      if (!Array.isArray(msg.result?.tools)) throw new Error("bad tools/list");
      listTimes.push(dtMs);
    }
    listTimes.sort((a, b) => a - b);

    // Measure stdio wt_status across 50 worktrees (500 calls)
    const statusTimes = [];
    for (let i = 0; i < 500; i++) {
      const { dtMs, msg } = await stdioCall("tools/call", { name: "wt_status", arguments: {} });
      if (msg.result?.isError) throw new Error("wt_status error: " + JSON.stringify(msg));
      statusTimes.push(dtMs);
    }
    statusTimes.sort((a, b) => a - b);

    // Measure stdio wt_worktree_info inside real git worktree (100 calls)
    const worktreeDir = fs.existsSync("/Users/giga/.diri-odin/worktrees/anara-2fa41-7/apps/web")
      ? "/Users/giga/.diri-odin/worktrees/anara-2fa41-7/apps/web"
      : ROOT;
    const infoTimes = [];
    for (let i = 0; i < 100; i++) {
      const { dtMs, msg } = await stdioCall("tools/call", {
        name: "wt_worktree_info",
        arguments: { cwd: worktreeDir },
      });
      if (msg.result?.isError) throw new Error("wt_worktree_info error: " + JSON.stringify(msg));
      if (i === 0) {
        const parsed = JSON.parse(msg.result.content[0].text);
        if (!parsed.git?.repo || !parsed.git?.worktree) {
          throw new Error("git detection failed: " + JSON.stringify(parsed));
        }
      }
      infoTimes.push(dtMs);
    }
    infoTimes.sort((a, b) => a - b);

    mcp.stdin.end();

    // --- 2. Benchmark shared Streamable HTTP MCP (`POST /mcp` on single daemon, 50 concurrent agents!) ---
    let httpMcp = null;
    const probeAgent = new http.Agent({ keepAlive: true, maxSockets: 64 });
    try {
      const initPayload = JSON.stringify({
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: {},
      });
      await httpPostMcp(probeAgent, ctrlPort, initPayload);

      // Warmup
      const statusPayload = JSON.stringify({
        jsonrpc: "2.0",
        id: 2,
        method: "tools/call",
        params: { name: "wt_status", arguments: {} },
      });
      const infoPayload = JSON.stringify({
        jsonrpc: "2.0",
        id: 3,
        method: "tools/call",
        params: { name: "wt_worktree_info", arguments: { cwd: worktreeDir } },
      });
      const listPayload = JSON.stringify({
        jsonrpc: "2.0",
        id: 4,
        method: "tools/list",
        params: {},
      });
      for (let i = 0; i < 30; i++) {
        await httpPostMcp(probeAgent, ctrlPort, statusPayload);
      }

      // Sequential HTTP MCP latencies
      const httpList = [];
      for (let i = 0; i < 500; i++) {
        httpList.push((await httpPostMcp(probeAgent, ctrlPort, listPayload)).dtMs);
      }
      httpList.sort((a, b) => a - b);

      const httpStatus = [];
      for (let i = 0; i < 500; i++) {
        httpStatus.push((await httpPostMcp(probeAgent, ctrlPort, statusPayload)).dtMs);
      }
      httpStatus.sort((a, b) => a - b);

      const httpInfo = [];
      for (let i = 0; i < 100; i++) {
        httpInfo.push((await httpPostMcp(probeAgent, ctrlPort, infoPayload)).dtMs);
      }
      httpInfo.sort((a, b) => a - b);

      // 50 concurrent AI agents hammering the SINGLE shared daemon MCP endpoint (50 * 100 = 5,000 calls)
      const AGENTS = 50;
      const CALLS_PER_AGENT = 100;
      const concTimes = [];
      const t0 = process.hrtime.bigint();
      await Promise.all(
        Array.from({ length: AGENTS }, async () => {
          for (let i = 0; i < CALLS_PER_AGENT; i++) {
            const r = await httpPostMcp(probeAgent, ctrlPort, statusPayload);
            concTimes.push(r.dtMs);
          }
        })
      );
      const concSec = Number(process.hrtime.bigint() - t0) / 1e9;
      concTimes.sort((a, b) => a - b);

      httpMcp = {
        supported: true,
        daemon_processes_for_50_agents: 1,
        tools_list_ms: { p50: +percentile(httpList, 50).toFixed(4), p95: +percentile(httpList, 95).toFixed(4) },
        wt_status_50wt_ms: { p50: +percentile(httpStatus, 50).toFixed(4), p95: +percentile(httpStatus, 95).toFixed(4) },
        wt_worktree_info_ms: { p50: +percentile(httpInfo, 50).toFixed(4), p95: +percentile(httpInfo, 95).toFixed(4) },
        fifty_agents_conc_rps: +((AGENTS * CALLS_PER_AGENT) / concSec).toFixed(1),
        fifty_agents_conc_ms: {
          p50: +percentile(concTimes, 50).toFixed(4),
          p95: +percentile(concTimes, 95).toFixed(4),
          p99: +percentile(concTimes, 99).toFixed(4),
        },
      };
    } catch {
      httpMcp = { supported: false };
    }
    probeAgent.destroy();

    console.log(
      JSON.stringify({
        ok: true,
        bin: BIN,
        platform: `${os.platform()} ${os.arch()}`,
        worktrees_registered: 50,
        stdio_mcp: {
          processes_for_50_agents: 51,
          tools_list_ms: { p50: +percentile(listTimes, 50).toFixed(4), p95: +percentile(listTimes, 95).toFixed(4) },
          wt_status_50wt_ms: { p50: +percentile(statusTimes, 50).toFixed(4), p95: +percentile(statusTimes, 95).toFixed(4) },
          wt_worktree_info_ms: { p50: +percentile(infoTimes, 50).toFixed(4), p95: +percentile(infoTimes, 95).toFixed(4) },
        },
        shared_http_mcp: httpMcp,
      })
    );
  } finally {
    cleanup();
    await new Promise((r) => setTimeout(r, 200));
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
