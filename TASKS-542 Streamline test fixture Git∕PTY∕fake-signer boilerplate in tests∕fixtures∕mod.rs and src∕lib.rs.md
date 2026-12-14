# TASKS-542: Streamline test fixture Git/PTY/fake-signer boilerplate in tests/fixtures/mod.rs and src/lib.rs

Status: active

## Description

## Problem

Residual harness friction and avoidable per-call filesystem/process overhead remain across `tests/fixtures/mod.rs`, `src/lib.rs`, and integration test callers:

- `tests/fixtures/mod.rs:1034-1055` (`run_git_env`/`run_git`/`run_git_stdin`, 1,116 call sites) and `src/lib.rs:76-100` (`test_git::run_git_env`/`run_git_stdin`) allocate and delete a fresh throwaway `TempDir::new()` on every single `git` invocation solely to pass an empty `HOME`, even though `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, and `GIT_ATTR_NOSYSTEM=1` already isolate `git` from `HOME`.
- `tests/fixtures/mod.rs:1511-1523` (`add_task_worktree`) spawns two `git` processes (`git branch <branch> <base>` + `git worktree add <wt> <branch>`) instead of one (`git worktree add -b <branch> <wt> <base>`).
- `tests/fixtures/mod.rs:1925-1942` (`TestEnv::run_tasks_in_pty`) hardcodes `("NO_COLOR", "1")`, forcing styled-PTY callers in `tests/integration/presentation.rs:470-478, 756-762` and `tests/integration/tail.rs:18-44` to bypass `TestEnv` with per-file wrappers.
- `tests/integration/bare_worktrees_layout.rs:661-673` (`BareContainerFixture::run_in`) duplicates `run_tasks_piped` while omitting `.stdin(Stdio::null())`.
- Inline fake OpenPGP/SSH signer shell scripts are duplicated across `tests/integration/merge_signing_and_sync.rs:66-70, 535-546, 717-728, 804-827`, `tests/integration/bare_worktrees_layout.rs:483-489`, and `tests/integration/signing.rs:19-46, 263-294`.

## Fix Approach

- Eliminate per-call `TempDir::new()` churn in `tests/fixtures/mod.rs` (`run_git*`) and `src/lib.rs` (`test_git::run_git*`) by reusing a shared immutable empty directory (or existing fixture home dir) while keeping full ADR-0011 env isolation.
- Collapse `add_task_worktree` in `tests/fixtures/mod.rs` to a single `git worktree add -b <branch> <wt> <base>` call.
- Add a configurable styled-PTY helper on `TestEnv` (e.g., `run_tasks_in_pty_with_config`) and remove the redundant per-file PTY wrappers in `tests/integration/presentation.rs` and `tests/integration/tail.rs`.
- Delegate `BareContainerFixture::run_in` in `tests/integration/bare_worktrees_layout.rs` to `run_tasks_piped`.
- Centralize safe fake-signer script helpers in `tests/fixtures/mod.rs` (strictly preserving `#![deny(unsafe_code)]` on `tests/fixtures/mod.rs` and `tests/integration.rs` per ADR-0014) and update the duplicated inline signer scripts in `merge_signing_and_sync.rs`, `bare_worktrees_layout.rs`, and `signing.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
