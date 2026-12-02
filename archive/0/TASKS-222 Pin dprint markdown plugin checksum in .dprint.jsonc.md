# TASKS-222: Pin dprint markdown plugin checksum in .dprint.jsonc

Status: merged

## Description

Commit `7f5799c` pinned the `dprint` binary download in `.github/workflows/ci.yml` with a SHA-256 checksum, but `.dprint.jsonc:19` still loads `"https://plugins.dprint.dev/markdown-0.21.1.wasm"` without a content checksum.

`dprint` natively supports `url@<sha256>` checksum pinning in `.dprint.jsonc`, verifies the downloaded Wasm plugin against the digest before compiling it, and automatically preserves/updates the `@<sha256>` suffix when running `dprint config update`.

## Fix Approach

- Update `.dprint.jsonc:19` to append the verified SHA-256 digest of `markdown-0.21.1.wasm` (independently verified against both `https://plugins.dprint.dev/markdown-0.21.1.wasm` and `https://github.com/dprint/dprint-plugin-markdown/releases/download/0.21.1/plugin.wasm`):
  `"https://plugins.dprint.dev/markdown-0.21.1.wasm@064467750514c9ce5192b375582d762ec64cb3ba99673413fa86645d50406279"`
- Do not upgrade the plugin version in this task (keep formatting behavior unchanged while adding integrity verification).

## Verification

- Run `DPRINT_CACHE_DIR="$(mktemp -d)" bin/check-format` to verify a cold plugin download succeeds and passes checksum verification and formatting checks.
- Confirm that modifying the checksum in a temporary copy of `.dprint.jsonc` causes `dprint check` to fail with an invalid checksum error.
