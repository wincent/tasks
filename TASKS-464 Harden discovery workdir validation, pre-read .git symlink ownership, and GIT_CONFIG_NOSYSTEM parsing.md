# TASKS-464: Harden discovery workdir validation, pre-read .git symlink ownership, and GIT_CONFIG_NOSYSTEM parsing

Status: active

## Description

Source: `TASKS-454` (Security Findings 4 and 6) and `TASKS-455` (Correctness Finding 8).

## Problem

Three small gaps remain in `src/discovery.rs`:

1. `open_fail_closed` (`src/discovery.rs:1711-1735`) opens `gix` with `.with_enforced_trust(Trust::Full)` (which skips `gix`'s `core.worktree` ownership check) and only verifies `repo.workdir()` when `resolved_workdir` is `Some(_)`. When `resolved_workdir` is `None` (bare-layout gitdir or inside `.git/`) and repo config sets `core.bare = false` + `core.worktree = /other/user/dir`, `repo.workdir()` points to an unvalidated directory.
2. `probe_directory` (`src/discovery.rs:1284-1289`) calls `probe_git_dir_from_gitfile(&dot_git, cur, false)` before ownership of `cur` and `.git` (`lstat`) has been validated, deviating from ADR-0008's strict pre-read ownership order and surfacing file-type/size metadata about symlink targets in attacker-owned directories.
3. `DiscoveryEnv::from_process_env` (`src/discovery.rs:77-80`) matches `GIT_CONFIG_NOSYSTEM` case-sensitively against lowercase `"1" | "true" | "yes" | "on"`, whereas Git (`git_env_bool`) and `parse_git_bool` in the same file parse booleans case-insensitively.

## Fix Approach

- In `open_fail_closed` (`src/discovery.rs:1728-1731`), when `resolved_workdir` is `None` and `repo.workdir()` returns `Some(wd)`, validate ownership of `wd` against `check_owner` and `safe_directory_allows` (or fail closed if an unexpected unowned worktree is configured via `core.worktree`).
- Check ownership of `cur` and `.git` (`lstat`) before following a `.git` symlink to read a regular file in `probe_directory` (`src/discovery.rs:1284-1289`), while preserving early non-blocking rejection of FIFOs/non-regular `.git` and `HEAD` entries (`tests/integration/discovery.rs:1021-1130`).
- Lowercase the value (or use `parse_git_bool`) when reading `GIT_CONFIG_NOSYSTEM` in `DiscoveryEnv::from_process_env` (`src/discovery.rs:77-80`).
- Add targeted unit/integration tests in `src/discovery.rs` and `tests/integration/discovery.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
