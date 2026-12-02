# TASKS-250: Index recorded topics and precompute preview-mode worktree reservations in tasks cleanup

Status: active

## Description

From `TASKS-227` (finding #8, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled after `TASKS-236` and `TASKS-242` modify `internal/cli/command_cleanup.go`.

During `tasks cleanup` over B task branches, T recorded topics, and W worktrees:

1. `checkUnrecordedDestination` (`internal/cli/command_cleanup.go:628`) linearly scans the entire `topics` map for each branch/checkout and allocates `"refs/heads/" + topic` on every entry (`strings.EqualFold(destination(topic).ref(), ref)`), costing O(B * T) comparisons and allocations (twice per branch under `--apply`).
2. In preview mode (`!apply`), `cleanMergedBranch` calls `checkBranchReservations(retained, name)` (`internal/cli/cleanup_branches.go:74`) for every branch, running three `os.Lstat` calls (`rebase-merge`, `rebase-apply`, `BISECT_START`) and reading active rebase/bisect state across all W retained worktrees on every branch (O(B * W) syscalls).

## Fix Approach

- Build a lookup index in `cleanupPass` (`map[string]string` keyed by `strings.ToLower(destination(topic).ref())`, invalidated whenever `topics` is reloaded for a new `head.ID`) so `checkUnrecordedDestination` runs in O(1) without per-entry string allocations while preserving deterministic error reporting if multiple topics match case-insensitively.
- In preview mode (`!apply`), precompute the reserved-branch map (invalid worktrees, checked-out branches, rebase `head-name`/`update-refs`, and `BISECT_START`) once from `retained` before iterating `branches` in `internal/cli/cleanup_branches.go` / `internal/cli/command_cleanup.go` (preserving fresh per-branch checks under `--apply` per ADR-0009).
- Ensure existing cleanup branch/destination/rebase/bisect tests pass and add a unit test covering case-insensitive topic indexing and preview reservation parity.

## Verification

- Run `go test -race -count=1 ./internal/cli -run 'Test.*Cleanup'`.
- Run `bin/vet` and `bin/check-format`.
