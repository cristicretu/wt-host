# Releasing wt-host (Open Source)

`wt-host` ships as a single self-contained native binary (embedding `libwt_shim`, `wt-trampoline`, `wt_node_guard.cjs`, and `SKILL.md`), distributed via:

1. **npm (`npx wt-host` / `pnpm add -D wt-host`)** — zero Rust toolchain needed for users.
2. **GitHub Releases + `scripts/install.sh`** — direct tarball downloads for macOS (`arm64`, `x64`) and Linux (`x64`, `arm64`).
3. **Homebrew (`packaging/homebrew/wt-host.rb`)** — optional formula for a Homebrew tap.

## One-Time Setup Before Your First Public Release

1. **Create the npm scope** (either create the `@wt-host` npm org on npmjs.com, or rename `@wt-host/*` in `npm/wt-host/package.json`, `npm/wt-host/bin/wt-host.js`, and `npm/platforms/*/package.json` to your own npm scope).
2. **Add `NPM_TOKEN`** (an npm automation token with publish permission) to your GitHub repo secrets (`Settings -> Secrets and variables -> Actions -> NPM_TOKEN`).
3. **Update repo URLs** in `scripts/install.sh` and `packaging/homebrew/wt-host.rb` to match your GitHub `owner/wt-host`.

## Publishing a New Version

1. Bump `version` in `Cargo.toml` and sync npm manifests:
   ```bash
   node scripts/stage-npm.mjs --sync-only
   git commit -am "release: v0.1.0"
   ```
2. Tag and push:
   ```bash
   git tag v0.1.0
   git push origin main --tags
   ```
3. `.github/workflows/release.yml` automatically:
   - Compiles release binaries for `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu`.
   - Uploads tarballs + `.sha256` checksums to the GitHub Release.
   - Publishes all 4 platform packages (`@wt-host/*`) and the root `wt-host` package to npm.

## Local Packaging Smoke Check

Verify the npm tarballs locally before tagging:

```bash
cargo build --release
node scripts/stage-npm.mjs
(cd npm/wt-host && npm pack --dry-run)
(cd npm/platforms/darwin-arm64 && npm pack --dry-run)
```
