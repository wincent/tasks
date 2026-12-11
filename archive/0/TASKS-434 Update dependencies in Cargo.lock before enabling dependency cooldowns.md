# TASKS-434: Update dependencies in Cargo.lock before enabling dependency cooldowns

Status: merged

## Description

## Problem

`Cargo.lock` currently pins yanked `serde`, `serde_core`, and `serde_derive` `1.0.229` (causing `bin/install` and other `--locked` Cargo commands to emit yanked-crate warnings), along with several compatible patch/minor updates behind latest (`cpufeatures`, `getrandom`, `hybrid-array`, `jiff`, `jiff-core`, `jiff-static`, `memchr`, `r-efi`, and `serde_json`). Because `serde 1.0.230` was published recently (`2026-12-08`), perform one full dependency update pass before introducing a repo-local Cargo dependency cooldown.

## Fix Approach

- Run `cargo update` to refresh `Cargo.lock` to the latest Rust `1.100.1`-compatible versions (`Cargo.toml` direct dependency `gix` is already at `0.91.0`; verify no unexpected major/new dependencies are added per `docs/adrs/0005-minimize-dependency-footprint.md`).
- Confirm `cargo check --locked` and `cargo test --locked` emit zero yanked-crate warnings.
- Check whether the host/runtime crate counts cited in `docs/adrs/0013-rust-and-gitoxide-port.md` changed; update them only if they actually drifted.

## Verification

- `cargo check --locked`
- `bin/test`
- `bin/vet`
- `bin/check-format`
