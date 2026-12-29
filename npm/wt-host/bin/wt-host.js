#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const __dirname = path.dirname(fileURLToPath(import.meta.url));

const PLATFORM_PACKAGES = {
  "darwin-arm64": "@wt-host/darwin-arm64",
  "darwin-x64": "@wt-host/darwin-x64",
  "linux-x64": "@wt-host/linux-x64-gnu",
  "linux-arm64": "@wt-host/linux-arm64-gnu",
};

export function resolveBinaryPath() {
  if (process.env.WT_HOST_BIN && fs.existsSync(process.env.WT_HOST_BIN)) {
    return process.env.WT_HOST_BIN;
  }

  const key = `${process.platform}-${process.arch}`;
  const pkg = PLATFORM_PACKAGES[key];
  if (pkg) {
    try {
      return require.resolve(`${pkg}/bin/wt-host`);
    } catch {
      // Fall through to local/workspace fallback paths below.
    }
    const localPlatformBin = path.resolve(
      __dirname,
      "../../platforms",
      pkg.replace("@wt-host/", ""),
      "bin/wt-host"
    );
    if (fs.existsSync(localPlatformBin)) {
      return localPlatformBin;
    }
  }

  const cargoRelease = path.resolve(__dirname, "../../../target/release/wt-host");
  if (fs.existsSync(cargoRelease)) {
    return cargoRelease;
  }

  throw new Error(
    `wt-host native binary not found for ${key}. ` +
      `Expected optional dependency ${pkg || "(unsupported platform)"} to be installed.`
  );
}

// Execute CLI directly when invoked as a bin script.
const isDirect =
  process.argv[1] &&
  fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url));

if (isDirect) {
  let binPath;
  try {
    binPath = resolveBinaryPath();
  } catch (err) {
    console.error(`wt-host: ${err.message}`);
    process.exit(1);
  }

  const res = spawnSync(binPath, process.argv.slice(2), {
    stdio: "inherit",
    env: process.env,
  });

  if (res.signal) {
    process.kill(process.pid, res.signal);
  }
  process.exit(res.status == null ? 1 : res.status);
}
