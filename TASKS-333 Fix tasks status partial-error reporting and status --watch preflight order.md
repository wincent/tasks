# TASKS-333: Fix tasks status partial-error reporting and status --watch preflight order

Status: merged
Topic: rust

## Description

Fix partial-error handling and `--watch` preflight ordering in `tasks status` (`src/cli/workflow.rs:4798`, `src/cli/mod.rs:1290`) compared to Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **Partial-error reporting in `status` & `status --json` (`src/cli/workflow.rs:4798`, `src/cli/mod.rs:1290-1335`)**:
  - Accumulate scan, `claim-<N>.json`, and lock errors in `build_status_report` / `cmd_status` instead of failing fast on the first `?`.
  - Always write all valid active/blocked tasks and merge state to stdout (including valid JSON under `--json`), suppress the idle `No active runs, merges or blocked tasks.` line whenever errors exist, write all joined errors to stderr, and exit 1 (matching Go `internal/cli/status.go:167-215`).
  - Integrate with live/complete `TaskStore::scan` errors so unrecognized `.md` task files on `refs/heads/tasks` are reported as errors while still rendering valid tasks.
- **`status --watch` preflight order (`src/cli/mod.rs:1290-1305`)**:
  - Open the repository and verify `refs/heads/tasks` BEFORE checking whether stdin/stdout is a TTY (matching Go `internal/cli/cli.go:296`), so piped `tasks status --watch` outside a Git repo or in an uninitialized repo reports the repo/branch error first.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests covering corrupt `claim-<N>.json` alongside valid active/blocked tasks and `merge.lock` (both text and `--json`), unrecognized task filename partial errors, and piped `status --watch` outside a repo / in an uninitialized repo.

## Merged (2026-12-07T13:10:47Z)

Merged into `rust` at `e38c04c1c7ead7f0d1a21ca70f4c629e3a6fe383`.
