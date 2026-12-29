import { spawn } from "node:child_process";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "../..");
const BIN = path.join(ROOT, "target/release/wt-host");
const NODE_SERVER = path.join(__dirname, "node_server.mjs");

function percentile(sorted, p) {
  const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
  return sorted[idx];
}

function median(arr) {
  const s = [...arr].sort((a, b) => a - b);
  return percentile(s, 50);
}

function httpGetKeepAlive(agent, port, hostHeader, reqPath) {
  return new Promise((resolve, reject) => {
    const t0 = process.hrtime.bigint();
    const req = http.request(
      {
        hostname: "127.0.0.1",
        port,
        path: reqPath,
        method: "GET",
        agent,
        headers: hostHeader ? { Host: hostHeader } : {},
      },
      (res) => {
        let bytes = 0;
        res.on("data", (chunk) => {
          bytes += chunk.length;
        });
        res.on("end", () => {
          const dtMs = Number(process.hrtime.bigint() - t0) / 1e6;
          if (res.statusCode !== 200 || bytes === 0) {
            reject(new Error(`unexpected status=${res.statusCode} bytes=${bytes}`));
          } else {
            resolve(dtMs);
          }
        });
      }
    );
    req.on("error", reject);
    req.end();
  });
}

async function waitForHealth(port, timeoutMs = 10_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/api/health`);
      if (r.ok) return;
    } catch {}
    await new Promise((r) => setTimeout(r, 50));
  }
  throw new Error(`daemon health timed out on :${port}`);
}

async function runRound(agent, port, hostHeader, reqPath, count) {
  const samples = [];
  for (let i = 0; i < count; i++) {
    samples.push(await httpGetKeepAlive(agent, port, hostHeader, reqPath));
  }
  samples.sort((a, b) => a - b);
  return {
    p50: percentile(samples, 50),
    p95: percentile(samples, 95),
    p99: percentile(samples, 99),
  };
}

async function main() {
  const proxyPort = 47800;
  const controlPort = 47801;
  const ROUNDS = 7;
  const REQS_PER_ROUND = 500;

  const daemon = spawn(
    BIN,
    [
      "daemon",
      "--repo",
      "anara",
      "--port",
      String(proxyPort),
      "--control-port",
      String(controlPort),
      "--port-range-start",
      "47810",
    ],
    { stdio: ["ignore", "pipe", "pipe"] }
  );

  try {
    await waitForHealth(controlPort);

    // Register two real Node.js servers BOTH hardcoding port 3000 via Control API
    const regResp = await fetch(`http://127.0.0.1:${controlPort}/api/worktrees`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        name: "bench-a",
        command: ["node", NODE_SERVER],
        virtual_port: 3000,
        start_now: true,
        env: { TEST_WT_NAME: "bench-a", TEST_VIRTUAL_PORT: "3000" },
      }),
    });
    const reg = await regResp.json();
    if (!regResp.ok) throw new Error(`register failed: ${JSON.stringify(reg)}`);
    const realPort = reg.real_port;

    // Seed one cookie on bench-a (linked to bench-b) to measure proxy + Cookie Graph path too
    await fetch(`http://127.0.0.1:${controlPort}/api/cookies/link`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ from: "bench-a", to: "bench-b", bidirectional: true }),
    });

    const directAgent = new http.Agent({ keepAlive: true, maxSockets: 4 });
    const proxyAgent = new http.Agent({ keepAlive: true, maxSockets: 4 });
    const hostHdr = `bench-a.anara.localhost:${proxyPort}`;

    // Warmup
    await runRound(directAgent, realPort, null, "/whoami", 100);
    await runRound(proxyAgent, proxyPort, hostHdr, "/whoami", 100);

    // Interleaved A/B rounds: Direct vs Proxied (fast path, empty jar)
    const directP50 = [];
    const directP95 = [];
    const proxyP50 = [];
    const proxyP95 = [];
    for (let r = 0; r < ROUNDS; r++) {
      if (r % 2 === 0) {
        const d = await runRound(directAgent, realPort, null, "/whoami", REQS_PER_ROUND);
        const p = await runRound(proxyAgent, proxyPort, hostHdr, "/whoami", REQS_PER_ROUND);
        directP50.push(d.p50);
        directP95.push(d.p95);
        proxyP50.push(p.p50);
        proxyP95.push(p.p95);
      } else {
        const p = await runRound(proxyAgent, proxyPort, hostHdr, "/whoami", REQS_PER_ROUND);
        const d = await runRound(directAgent, realPort, null, "/whoami", REQS_PER_ROUND);
        directP50.push(d.p50);
        directP95.push(d.p95);
        proxyP50.push(p.p50);
        proxyP95.push(p.p95);
      }
    }

    // Now seed an active session cookie in jar and measure Cookie Graph merge path
    await httpGetKeepAlive(proxyAgent, proxyPort, hostHdr, "/set-cookie?name=better-auth.session_token&value=bench_tok");
    const cookieProxyP50 = [];
    const cookieProxyP95 = [];
    for (let r = 0; r < ROUNDS; r++) {
      const p = await runRound(proxyAgent, proxyPort, hostHdr, "/whoami", REQS_PER_ROUND);
      cookieProxyP50.push(p.p50);
      cookieProxyP95.push(p.p95);
    }

    directAgent.destroy();
    proxyAgent.destroy();

    const d50 = median(directP50);
    const d95 = median(directP95);
    const p50 = median(proxyP50);
    const p95 = median(proxyP95);
    const c50 = median(cookieProxyP50);
    const c95 = median(cookieProxyP95);

    console.log(
      JSON.stringify(
        {
          platform: `${os.platform()} ${os.arch()} (${os.cpus()[0]?.model || "cpu"})`,
          node: process.version,
          rounds: ROUNDS,
          requests_per_round: REQS_PER_ROUND,
          total_measured_requests: ROUNDS * REQS_PER_ROUND * 3,
          direct_ms: { p50: +d50.toFixed(3), p95: +d95.toFixed(3) },
          proxied_fast_path_ms: { p50: +p50.toFixed(3), p95: +p95.toFixed(3) },
          proxied_cookie_jar_ms: { p50: +c50.toFixed(3), p95: +c95.toFixed(3) },
          overhead_fast_path_ms: {
            p50: +(p50 - d50).toFixed(3),
            p95: +(p95 - d95).toFixed(3),
          },
          overhead_cookie_jar_ms: {
            p50: +(c50 - d50).toFixed(3),
            p95: +(c95 - d95).toFixed(3),
          },
        },
        null,
        2
      )
    );
  } finally {
    daemon.kill("SIGTERM");
    await new Promise((r) => daemon.once("exit", r));
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
