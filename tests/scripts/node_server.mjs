import http from "node:http";
import crypto from "node:crypto";

const WT = process.env.TEST_WT_NAME || process.env.WT_HOST_WORKTREE || "unknown";
const VIRT_PORT = Number(process.env.TEST_VIRTUAL_PORT || 3000);
const EXTRA_PORT = process.env.TEST_EXTRA_PORT ? Number(process.env.TEST_EXTRA_PORT) : null;

function parseCookies(header) {
  const out = {};
  if (!header) return out;
  for (const part of header.split(";")) {
    const idx = part.indexOf("=");
    if (idx > 0) {
      out[part.slice(0, idx).trim()] = part.slice(idx + 1).trim();
    }
  }
  return out;
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url || "/", `http://localhost:${VIRT_PORT}`);

  if (url.pathname === "/whoami") {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        wt: WT,
        runtime: "node",
        reported_port: server.address()?.port,
        env_url: process.env.WT_HOST_URL || null,
        env_worktree: process.env.WT_HOST_WORKTREE || null,
        env_real_port: process.env.WT_HOST_REAL_PORT || null,
      })
    );
    return;
  }

  if (url.pathname === "/ssr-self") {
    // Hardcoded internal SSR fetch to http://localhost:3000/whoami!
    const r = await fetch(`http://localhost:${VIRT_PORT}/whoami`);
    const data = await r.json();
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ caller: WT, ssr_hit: data.wt, reported_port: data.reported_port }));
    return;
  }

  if (url.pathname === "/inspect-headers") {
    res.writeHead(200, {
      "content-type": "application/json",
      "access-control-allow-origin": `http://localhost:${VIRT_PORT}`,
    });
    res.end(
      JSON.stringify({
        wt: WT,
        host: req.headers.host || null,
        origin: req.headers.origin || null,
        referer: req.headers.referer || null,
        x_forwarded_host: req.headers["x-forwarded-host"] || null,
        x_forwarded_proto: req.headers["x-forwarded-proto"] || null,
        x_wt_worktree: req.headers["x-wt-host-worktree"] || null,
        cookies: parseCookies(req.headers.cookie),
        raw_cookie: req.headers.cookie || "",
      })
    );
    return;
  }

  if (url.pathname === "/redirect-local") {
    res.writeHead(302, {
      location: `http://localhost:${VIRT_PORT}/after-redirect?from=${WT}`,
    });
    res.end();
    return;
  }

  if (url.pathname === "/set-cookie") {
    const name = url.searchParams.get("name") || "session";
    const value = url.searchParams.get("value") || `tok_${WT}`;
    const domain = url.searchParams.get("domain");
    const hostPrefix = url.searchParams.get("host_prefix") === "1";
    const cookieName = hostPrefix ? `__Host-${name}` : name;
    let sc = `${cookieName}=${value}; Path=/; HttpOnly; SameSite=Lax`;
    if (hostPrefix || url.searchParams.get("secure") === "1") {
      sc += "; Secure";
    }
    if (domain) {
      sc += `; Domain=${domain}`;
    }
    res.writeHead(200, {
      "content-type": "application/json",
      "set-cookie": sc,
    });
    res.end(JSON.stringify({ ok: true, wt: WT, set: cookieName, value }));
    return;
  }

  if (url.pathname === "/logout") {
    const name = url.searchParams.get("name") || "session";
    const sc = `${name}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax`;
    res.writeHead(200, {
      "content-type": "application/json",
      "set-cookie": sc,
    });
    res.end(JSON.stringify({ ok: true, wt: WT, cleared: name }));
    return;
  }

  if (url.pathname === "/oauth/start") {
    const state = url.searchParams.get("state") || `state_${WT}`;
    const proxyPort = url.searchParams.get("proxy_port") || String(VIRT_PORT);
    const redirectUri = encodeURIComponent(
      `http://localhost:${proxyPort}/api/better-auth/callback/google`
    );
    res.writeHead(302, {
      "set-cookie": `__Secure-better-auth.state=${state}; Path=/; HttpOnly; Secure; SameSite=Lax`,
      location: `https://accounts.google.com/o/oauth2/v2/auth?client_id=test&redirect_uri=${redirectUri}&state=${state}`,
    });
    res.end();
    return;
  }

  if (url.pathname === "/api/better-auth/callback/google") {
    const state = url.searchParams.get("state");
    const cookies = parseCookies(req.headers.cookie);
    const storedState = cookies["__Secure-better-auth.state"];
    if (!state || storedState !== state) {
      res.writeHead(400, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          error: "state_mismatch",
          wt: WT,
          query_state: state,
          cookie_state: storedState || null,
        })
      );
      return;
    }
    res.writeHead(302, {
      "set-cookie": [
        `better-auth.session_token=oauth_sess_${WT}_${state}; Path=/; HttpOnly; SameSite=Lax`,
        `__Secure-better-auth.state=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax`,
      ],
      location: `/dashboard?authed=${WT}`,
    });
    res.end();
    return;
  }

  if (url.pathname === "/dashboard") {
    const cookies = parseCookies(req.headers.cookie);
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        wt: WT,
        session: cookies["better-auth.session_token"] || null,
        cookies,
      })
    );
    return;
  }

  res.writeHead(200, { "content-type": "text/plain" });
  res.end(`ok:${WT}`);
});

// Minimal RFC 6455 WebSocket upgrade handler (echoes text frames prefixed with `ws:<WT>:`).
server.on("upgrade", (req, socket) => {
  const key = req.headers["sec-websocket-key"];
  if (!key) {
    socket.destroy();
    return;
  }
  const accept = crypto
    .createHash("sha1")
    .update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
    .digest("base64");

  socket.write(
    "HTTP/1.1 101 Switching Protocols\r\n" +
      "Upgrade: websocket\r\n" +
      "Connection: Upgrade\r\n" +
      `X-Test-Session: ${parseCookies(req.headers.cookie).session || "none"}\r\n` +
      `Sec-WebSocket-Accept: ${accept}\r\n\r\n`
  );

  socket.on("data", (buf) => {
    if (buf.length < 2) return;
    const opcode = buf[0] & 0x0f;
    if (opcode === 0x8) {
      socket.end();
      return;
    }
    const masked = (buf[1] & 0x80) !== 0;
    let payloadLen = buf[1] & 0x7f;
    let offset = 2;
    if (payloadLen === 126) {
      payloadLen = buf.readUInt16BE(2);
      offset = 4;
    }
    let payload;
    if (masked) {
      const mask = buf.subarray(offset, offset + 4);
      offset += 4;
      payload = Buffer.alloc(payloadLen);
      for (let i = 0; i < payloadLen; i++) {
        payload[i] = buf[offset + i] ^ mask[i % 4];
      }
    } else {
      payload = buf.subarray(offset, offset + payloadLen);
    }
    const reply = Buffer.from(`ws:${WT}:${req.headers.host}:${payload.toString("utf8")}`);
    const frame = Buffer.alloc(2 + reply.length);
    frame[0] = 0x81; // FIN + text frame
    frame[1] = reply.length;
    reply.copy(frame, 2);
    socket.write(frame);
  });
});

const BIND_HOST = process.env.TEST_BIND_HOST || "127.0.0.1";
server.listen(VIRT_PORT, BIND_HOST, () => {
  console.log(`READY wt=${WT} host=${BIND_HOST} port=${server.address().port}`);
});

let extraServer = null;
if (EXTRA_PORT) {
  extraServer = http.createServer((_req, res) => {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ wt: WT, extra_port: extraServer.address().port }));
  });
  extraServer.listen(EXTRA_PORT, "127.0.0.1", () => {
    console.log(`EXTRA_READY wt=${WT} extra_port=${extraServer.address().port}`);
  });
}

process.on("SIGTERM", () => {
  if (extraServer) extraServer.close();
  server.close(() => process.exit(0));
});
