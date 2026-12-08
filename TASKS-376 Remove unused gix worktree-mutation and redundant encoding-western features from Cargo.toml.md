# TASKS-376: Remove unused gix worktree-mutation and redundant encoding-western features from Cargo.toml

Status: active

## Description

Split from `TASKS-362` (#1) (Dead-code and unused-assets audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `Cargo.toml:15-20`
- `Cargo.lock`
- `docs/adrs/0005-minimize-dependency-footprint.md`

## Problem

`Cargo.toml` enables the `gix` `"worktree-mutation"` feature, which pulls in `gix-worktree-state`, `io-close`, `gix-worktree/add`, `gix-worktree/remove`, `dua-core`, and five `crossbeam-*` crates despite zero call sites in `src/` or `tests/` using any `#[cfg(feature = "worktree-mutation")]` API (`src/worktrees.rs` and `src/inspect.rs` implement fail-closed worktree creation, checkout, and removal directly, and `"status"` is already listed separately). Additionally, `"encoding-western"` (`Cargo.toml:19`) is already implied by `"encoding-legacy"` (`Cargo.toml:20`).

## Fix Approach

- Remove `"worktree-mutation"` and redundant `"encoding-western"` from `gix` features in `Cargo.toml`.
- Update `Cargo.lock` (for example via `cargo update --workspace` or `cargo check`) so unused crates are removed from builds and release `THIRD-PARTY-NOTICES.txt`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
