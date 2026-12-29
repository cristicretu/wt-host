const WT = process.env.TEST_WT_NAME || process.env.WT_HOST_WORKTREE || "unknown";
const VIRT_PORT = Number(process.env.TEST_VIRTUAL_PORT || 3000);

const server = Bun.serve({
  port: VIRT_PORT,
  hostname: "127.0.0.1",
  async fetch(req) {
    const url = new URL(req.url);
    if (url.pathname === "/whoami") {
      return Response.json({
        wt: WT,
        runtime: "bun",
        reported_port: server.port,
        env_worktree: process.env.WT_HOST_WORKTREE || null,
      });
    }
    if (url.pathname === "/ssr-self") {
      const r = await fetch(`http://localhost:${VIRT_PORT}/whoami`);
      const data = (await r.json()) as { wt: string; reported_port: number };
      return Response.json({
        caller: WT,
        runtime: "bun",
        ssr_hit: data.wt,
        reported_port: data.reported_port,
      });
    }
    return new Response(`ok:${WT}:bun`);
  },
});

console.log(`READY_BUN wt=${WT} port=${server.port}`);
