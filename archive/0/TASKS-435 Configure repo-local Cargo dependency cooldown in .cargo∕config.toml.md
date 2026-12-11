# TASKS-435: Configure repo-local Cargo dependency cooldown in .cargo/config.toml

Status: merged

## Description

## Problem

This repository targets Rust/Cargo `1.100.1` (`Cargo.toml:5`), which supports native dependency cooldowns (RFC 3923) via `[registry] global-min-publish-age`, but has no repo-local `.cargo/config.toml`. Without a repo-local setting, dependency resolution in CI, other contributors' environments, and sandboxed sessions (which use an isolated `CARGO_HOME` instead of `~/.cargo/config.toml`) has no minimum publish age protection.

Note: Run after `TASKS-434` (the pre-cooldown full dependency update) so recently published `serde 1.0.230` is already recorded in `Cargo.lock`.

## Fix Approach

- Add `.cargo/config.toml` at the repository root with:
  - `[registry]`
  - `global-min-publish-age = "7 days"`
  - A brief comment noting the one-off override for urgent security or yank fixes (`CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow`).
- Verify `cargo 1.100.1` accepts `.cargo/config.toml` cleanly without unused-config-key warnings (`cargo check --locked` and `cargo update --dry-run`), and confirm `--locked` builds (`bin/test`, `bin/vet`) continue to pass with existing `Cargo.lock` entries preserved.
- Optionally add a concise one-line mention in `CONTRIBUTING.md` if appropriate (keep docs minimal).

## Verification

- `cargo check --locked`
- `cargo update --dry-run`
- `bin/test`
- `bin/vet`
- `bin/check-format`
