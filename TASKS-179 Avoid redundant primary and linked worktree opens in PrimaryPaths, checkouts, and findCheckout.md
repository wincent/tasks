# TASKS-179: Avoid redundant primary and linked worktree opens in PrimaryPaths, checkouts, and findCheckout

Status: merged

## Description

Split from TASKS-167 (Performance audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 4).

### Problem

1. `Repository.PrimaryPaths()` (`internal/git/worktrees.go:79-90`) opens `paths.CommonDir` via `Open()` and calls `primary.Paths()` before closing the handle; `checkouts(repo)` (`internal/cli/worktrees.go:41-78`) and `cleanupPass.freshCheckouts()` (`internal/cli/command_cleanup.go:254-286`) then immediately open the exact same primary repository a second time via `git.OpenCheckout(primary.WorkDir)`.
2. `checkouts(repo)` calls full `git.OpenCheckout` on every linked worktree in the repository on every invocation (3x per `tasks merge` at `internal/cli/merge.go:93,228,337`; 4x per `tasks run`/`tasks go` via `launch.go:142`).
3. Even when `--worktree PATH` is explicitly specified (including every `launch.go:316` -> `mergeWork` call), `findCheckout` (`internal/cli/worktrees.go:95-159`) still calls `checkouts(repo)` and opens every unrelated worktree before filtering to `selected`.

### Fix Approach

- Replace `PrimaryPaths` + `OpenCheckout(primary.WorkDir)` in `checkouts` and `freshCheckouts` with a single `git.OpenCheckout(paths.CommonDir)` (or a helper returning primary `CheckoutSummary`), eliminating the double open of the primary repository.
- In `findCheckout` (`internal/cli/worktrees.go:95-159`), when `selected != ""`, match `selected` against primary and linked worktree paths from `PathsAndWorktrees` (handling symlinks/canonical paths identically) and call `git.OpenCheckout` only on the matching worktree instead of opening every worktree in the repo.
- Preserve all error messages for missing, ambiguous, detached, or mismatched `--worktree` paths.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Worktree|Test.*Primary'`
- `go test -race ./internal/cli -run 'Test.*Worktree|Test.*Merge|Test.*Cleanup|Test.*Topic|Test.*Workflow'`
