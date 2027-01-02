import { spawn } from "node:child_process";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");
const BIN = process.env.WT_HOST_BIN || path.join(ROOT, "target/release/wt-host");
const NODE_SERVER = path.join(ROOT, "tests/scripts/node_server.mjs");

function percentile(sorted, p) {
  const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
  return sorted[idx];
}

function httpGet(agent, port, hostHeader, reqPath, extraHeaders = {}) {
  return new Promise((resolve, reject) => {
    const t0 = process.hrtime.bigint();
    const req = http.request(
      {
        hostname: "127.0.0.1",
        port,
        path: reqPath,
        method: "GET",
        agent,
        headers: {
          ...(hostHeader ? { Host: hostHeader } : {}),
          ...extraHeaders,
        },
      },
      (res) => {
        let body = "";
        res.on("data", (c) => {
          body += c;
        });
        res.on("end", () => {
          const dtMs = Number(process.hrtime.bigint() - t0) / 1e6;
          if (res.statusCode !== 200) {
            reject(new Error(`status=${res.statusCode} body=${body.slice(0, 120)}`));
          } else {
            resolve({ dtMs, body, setCookies: res.headers["set-cookie"] });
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
    await new Promise((r) => setTimeout(r, 30));
  }
  throw new Error(`daemon health timed out on :${port}`);
}

async function main() {
  const portOffset = Number(process.env.BENCH_PORT_OFFSET || 0);
  const proxyPort = 48100 + portOffset;
  const controlPort = 48101 + portOffset;
  const rangeStart = 48200 + portOffset;

  const NUM_WORKTREES = 50;
  const ACTIVE_BACKENDS = 4; // 4 real managed Node.js servers + 46 sleeping/registered worktrees = 50 total
  const SEQ_REQS = 1500;
  const CONC_WORKERS = 32;
  const CONC_REQS_PER_WORKER = 250; // 8,000 concurrent requests total

  // Realistic browser Cookie header (10 cookies like Anara/Better-Auth/PostHog/Stripe)
  let BROWSER_COOKIE = [
    "ph_phc_abc123_posthog=%7B%22distinct_id%22%3A%22u_12345%22%7D",
    "_ga=GA1.1.987654321.1700000000",
    "_ga_XYZ=GS1.1.1700000000.1.1.1700000100.0.0.0",
    "__stripe_mid=11111111-2222-3333-4444-555555555555",
    "__stripe_sid=aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
    "theme=dark",
    "sidebar_collapsed=false",
    "locale=en-US",
    "better-auth.session_token=stale_old_token",
    "__Host-anara_dt=device_tok_999",
  ].join("; ");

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
      String(rangeStart),
    ],
    { stdio: ["ignore", "pipe", "pipe"] }
  );

  let stderrBuf = "";
  daemon.stderr.on("data", (d) => {
    stderrBuf += d.toString();
  });

  try {
    await waitForHealth(controlPort);

    // Register 50 worktrees (wt-00 .. wt-49). Last 4 (wt-46..wt-49) are live managed Node servers
    // hardcoding :3000 so lookups hit the tail of the 50-worktree table AND exercise managed child checks!
    const liveWts = [];
    for (let i = 0; i < NUM_WORKTREES; i++) {
      const name = `wt-${String(i).padStart(2, "0")}`;
      const isLive = i >= NUM_WORKTREES - ACTIVE_BACKENDS;
      const body = isLive
        ? {
            name,
            command: ["node", NODE_SERVER],
            virtual_port: 3000,
            start_now: true,
            env: { TEST_WT_NAME: name, TEST_VIRTUAL_PORT: "3000" },
          }
        : {
            name,
            command: ["node", NODE_SERVER],
            virtual_port: 3000,
            idle_timeout_secs: 300,
            start_now: false,
            env: { TEST_WT_NAME: name, TEST_VIRTUAL_PORT: "3000" },
          };
      const resp = await fetch(`http://127.0.0.1:${controlPort}/api/worktrees`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
      });
      const json = await resp.json();
      if (!resp.ok) throw new Error(`register ${name} failed: ${JSON.stringify(json)}`);
      if (isLive) liveWts.push({ name, host: `${name}.anara.localhost:${proxyPort}`, realPort: json.real_port });
    }

    // Wire up cookie graph links between the live worktrees & seed realistic auth cookies in jars!
    await fetch(`http://127.0.0.1:${controlPort}/api/cookies/group`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        name: "live-ring",
        members: liveWts.map((w) => w.name),
      }),
    });

    const setupAgent = new http.Agent({ keepAlive: true, maxSockets: 8 });
    // Seed 3 authoritative cookies via wt-46 (propagated to wt-47, wt-48, wt-49!)
    const login = await httpGet(setupAgent, proxyPort, liveWts[0].host, "/set-cookie?name=better-auth.session_token&value=live_sess_v1");
    const marker = login.setCookies?.find((s) => s.startsWith("wt_host_browser="))?.split(";")[0];
    if (marker) BROWSER_COOKIE += `; ${marker}`;
    const profile = marker ? { Cookie: marker } : {};
    await httpGet(setupAgent, proxyPort, liveWts[0].host, "/set-cookie?name=session&value=host_sess_v1&host_prefix=1", profile);
    await httpGet(setupAgent, proxyPort, liveWts[0].host, "/set-cookie?name=better-auth.session_data&value=payload_abc123", profile);
    // Drain initial dirty Set-Cookie on each live worktree so benchmark measures steady-state logged-in traffic
    for (const w of liveWts) {
      const check = await httpGet(setupAgent, proxyPort, w.host, "/inspect-headers", {
        Cookie: BROWSER_COOKIE,
        Origin: `http://${w.host}`,
        Referer: `http://${w.host}/docs/123`,
      });
      const parsed = JSON.parse(check.body);
      if (
        parsed.wt !== w.name ||
        parsed.host !== "localhost:3000" ||
        parsed.origin !== "http://localhost:3000" ||
        parsed.cookies["better-auth.session_token"] !== "live_sess_v1" ||
        parsed.cookies["__Host-session"] !== "host_sess_v1" ||
        parsed.cookies["theme"] !== "dark"
      ) {
        throw new Error(`correctness check failed on ${w.name}: ${check.body}`);
      }
    }
    setupAgent.destroy();

    const target = liveWts[liveWts.length - 1]; // wt-49 (50th worktree)
    const reqHeaders = {
      Cookie: BROWSER_COOKIE,
      Origin: `http://${target.host}`,
      Referer: `http://${target.host}/workspace/doc-1`,
    };

    // Warmup
    const seqAgent = new http.Agent({ keepAlive: true, maxSockets: 2 });
    const directAgent = new http.Agent({ keepAlive: true, maxSockets: 2 });
    for (let i = 0; i < 200; i++) {
      await httpGet(seqAgent, proxyPort, target.host, "/whoami", reqHeaders);
      await httpGet(directAgent, target.realPort, null, "/whoami", reqHeaders);
    }

    // Workload A: Sequential latency on 50th logged-in worktree (Direct vs Proxied)
    const directTimes = [];
    for (let i = 0; i < SEQ_REQS; i++) {
      const r = await httpGet(directAgent, target.realPort, null, "/whoami", reqHeaders);
      directTimes.push(r.dtMs);
    }
    const seqTimes = [];
    for (let i = 0; i < SEQ_REQS; i++) {
      const r = await httpGet(seqAgent, proxyPort, target.host, "/whoami", reqHeaders);
      seqTimes.push(r.dtMs);
    }
    directTimes.sort((a, b) => a - b);
    seqTimes.sort((a, b) => a - b);
    seqAgent.destroy();
    directAgent.destroy();

    // Workload B: 32 concurrent workers hammering across the 4 live logged-in worktrees (8,000 requests total)
    const concAgent = new http.Agent({ keepAlive: true, maxSockets: CONC_WORKERS });
    const concTimes = [];
    const tConcStart = process.hrtime.bigint();
    await Promise.all(
      Array.from({ length: CONC_WORKERS }, async (_, workerIdx) => {
        const w = liveWts[workerIdx % liveWts.length];
        const hdrs = {
          Cookie: BROWSER_COOKIE,
          Origin: `http://${w.host}`,
          Referer: `http://${w.host}/workspace/doc-${workerIdx}`,
        };
        for (let i = 0; i < CONC_REQS_PER_WORKER; i++) {
          const r = await httpGet(concAgent, proxyPort, w.host, "/whoami", hdrs);
          concTimes.push(r.dtMs);
        }
      })
    );
    const concTotalSec = Number(process.hrtime.bigint() - tConcStart) / 1e9;
    concTimes.sort((a, b) => a - b);
    concAgent.destroy();

    const concTotalReqs = CONC_WORKERS * CONC_REQS_PER_WORKER;
    const concRps = concTotalReqs / concTotalSec;

    // Final correctness check after heavy load
    const verifyAgent = new http.Agent({ keepAlive: true, maxSockets: 2 });
    const finalCheck = await httpGet(verifyAgent, proxyPort, target.host, "/inspect-headers", reqHeaders);
    const finalJson = JSON.parse(finalCheck.body);
    verifyAgent.destroy();
    const ok =
      finalJson.wt === target.name &&
      finalJson.cookies["better-auth.session_token"] === "live_sess_v1" &&
      finalJson.cookies["__Host-session"] === "host_sess_v1" &&
      finalJson.cookies["theme"] === "dark";

    if (!ok) {
      throw new Error(`post-load parity check failed: ${finalCheck.body}`);
    }

    const result = {
      ok,
      bin: BIN,
      platform: `${os.platform()} ${os.arch()} (${os.cpus()[0]?.model || "cpu"})`,
      worktrees_registered: NUM_WORKTREES,
      seq_reqs: SEQ_REQS,
      conc_workers: CONC_WORKERS,
      conc_reqs: concTotalReqs,
      direct_seq_ms: {
        p50: +percentile(directTimes, 50).toFixed(4),
        p95: +percentile(directTimes, 95).toFixed(4),
      },
      proxy_seq_ms: {
        p50: +percentile(seqTimes, 50).toFixed(4),
        p95: +percentile(seqTimes, 95).toFixed(4),
        p99: +percentile(seqTimes, 99).toFixed(4),
      },
      proxy_seq_overhead_ms: {
        p50: +(percentile(seqTimes, 50) - percentile(directTimes, 50)).toFixed(4),
        p95: +(percentile(seqTimes, 95) - percentile(directTimes, 95)).toFixed(4),
      },
      concurrent_rps: +concRps.toFixed(1),
      concurrent_ms: {
        p50: +percentile(concTimes, 50).toFixed(4),
        p95: +percentile(concTimes, 95).toFixed(4),
        p99: +percentile(concTimes, 99).toFixed(4),
      },
    };
    console.log(JSON.stringify(result));
  } catch (err) {
    console.error("BENCH ERROR:", err, "\nSTDERR:", stderrBuf);
    process.exit(1);
  } finally {
    daemon.kill("SIGTERM");
    await new Promise((r) => daemon.once("exit", r));
  }
}

main();
