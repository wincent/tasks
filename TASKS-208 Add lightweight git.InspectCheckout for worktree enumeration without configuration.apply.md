# TASKS-208: Add lightweight git.InspectCheckout for worktree enumeration without configuration.apply

Status: active

## Description

Worktree enumeration in `internal/cli/worktrees.go:41-99,140,179` (`primaryCheckout`, `checkoutsWithCaller`, `findSelectedCheckout`), `internal/cli/command_cleanup.go:292,312,338` (`(*cleanupPass).freshCheckouts`), and `internal/store/preview.go:129` (`inspectWithDetailed`) calls `git.OpenCheckout(tree.Path)` (`internal/git/native.go:263-355`), reads only `Paths` and `Head`, and immediately closes the handle.

On every linked worktree, `openRepositoryWithPreOpenWork` runs the full open pipeline: re-reading global/XDG/system configs, re-validating `<commondir>/config`, opening the repository, and running `configuration.apply(repo)` (which re-reads all config files again, re-evaluates the `hasconfig` graph, allocates a native `task_config_overlay`, and attaches it via `git_repository_set_config`) even though neither `readPaths` nor `readHead` uses that overlay. A single `tasks merge` across W worktrees executes up to 3*W full `OpenCheckout` cycles.

## Fix Approach

- Add a lightweight `git.InspectCheckout(path)` (and a batched `(*Repository).InspectCheckouts(paths []string)` helper) in `internal/git/native.go` that preserves all ADR-0008 per-worktree ownership, `safe.bareRepository`, and repository format/config safety checks, shares one `preOpenConfiguration` capture across worktrees belonging to the same repository, reads `readPaths` and `readHead`, and closes the native handle without calling `configuration.apply(repo)` or allocating a `task_config_overlay`.
- Switch read-only worktree inspection call sites in `internal/cli/worktrees.go`, `internal/cli/command_cleanup.go`, and `internal/store/preview.go` to use `InspectCheckout` / `InspectCheckouts`.
- Add unit tests in `internal/git/` verifying that `InspectCheckout` / `InspectCheckouts` enforce the exact same ownership, bare-discovery, format, and symlink safety rejections as `OpenCheckout` while returning identical `Paths` and `Head` metadata.

## Verification

- Run `go test -race ./internal/git ./internal/store ./internal/cli -run 'Test.*Worktree|Test.*Checkout|Test.*Cleanup|Test.*Merge|Test.*Ownership'`.
- Run `bin/vet` and `bin/check-format`.
