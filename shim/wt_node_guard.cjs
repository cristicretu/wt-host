"use strict";
/*
 * wt_node_guard.cjs — Fallback guard for macOS SIP-stripped absolute-path `node` invocations.
 *
 * When a SIP-protected shell (/bin/sh) invokes `/abs/path/to/node script.js` directly
 * (bypassing PATH and therefore wt-trampoline), macOS strips DYLD_INSERT_LIBRARIES
 * while preserving NODE_OPTIONS and WT_SHIM_DYLIB.
 *
 * On normal launches (via wt-trampoline or non-SIP parents), DYLD_INSERT_LIBRARIES is
 * already set and this script returns immediately in <0.1ms.
 */
if (
  process.platform === "darwin" &&
  process.env.WT_SHIM_DYLIB &&
  !process.env.WT_NODE_GUARD_DONE
) {
  const shim = process.env.WT_SHIM_DYLIB;
  const current = process.env.DYLD_INSERT_LIBRARIES || "";
  if (!current.includes(shim)) {
    const { spawnSync } = require("node:child_process");
    const nextDyld = current ? `${shim}:${current}` : shim;
    const args = [...process.execArgv, ...process.argv.slice(1)];
    const res = spawnSync(process.execPath, args, {
      stdio: "inherit",
      env: {
        ...process.env,
        DYLD_INSERT_LIBRARIES: nextDyld,
        WT_NODE_GUARD_DONE: "1",
      },
    });
    if (res.signal) {
      process.kill(process.pid, res.signal);
    }
    process.exit(res.status == null ? 1 : res.status);
  }
}
