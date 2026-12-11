# TASKS-395: Centralize isolated #[cfg(test)] git helper across src/ unit tests

Status: merged

## Description

Follow-up from the final read-only audit review at `HEAD` `ab6f38f5c5f1f1e4357ff4fcc7668d37ed183367`.

## References

- `src/lib.rs` (ideal home for a shared `#[cfg(test)] pub(crate) mod test_git` helper without touching `tests/common/mod.rs`)
- `src/store/scan.rs:1067`
- `src/store/history.rs:693,722,771`
- `src/store/bootstrap.rs:586,644`
- `src/store/commit.rs:1152`
- `src/inspect.rs:1422`
- `src/history.rs:926`
- `src/cli/workflow/worktrees.rs:1027`
- `tests/fixtures/mod.rs:21-43` (`SCRUBBED_ENV_VARS` reference set)

## Problem

Ten duplicated `#[cfg(test)]` `Command::new("git")` blocks across 7 `src/` files omit `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_CEILING_DIRECTORIES`, `GIT_DISCOVERY_ACROSS_FILESYSTEM`, `GIT_AUTHOR_DATE`, `GIT_COMMITTER_DATE`, `GIT_CONFIG`, and isolated `HOME`/`XDG_CONFIG_HOME`, leaving unit tests exposed to host Git environment overrides and `~/.config/git/ignore`.

## Fix Approach

- Add a small safe `#[cfg(test)]` helper (for example `crate::test_git_cmd(dir)` / `crate::run_test_git(dir, args)` in `src/lib.rs`, under `#![deny(unsafe_code)]` rather than inside `tests/common/mod.rs`) that scrubs all host Git/env vars matching `tests/fixtures/mod.rs` and sets `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, and isolated temp/nonexistent `HOME`/`XDG_CONFIG_HOME`.
- Replace all 10 duplicated `Command::new("git")` unit-test helpers in `src/` with the shared helper.

## Verification

- `GIT_OBJECT_DIRECTORY=/nonexistent GIT_CEILING_DIRECTORIES=/ GIT_AUTHOR_DATE=invalid cargo test --lib`
- `bin/test`
- `bin/vet`
- `bin/check-format`
